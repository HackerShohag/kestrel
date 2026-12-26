// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2007 Rusty Russell IBM Corporation

// Translated in part (the split and the packed ring, with indirect
// descriptors) from Linux 7.3.5's drivers/virtio/virtio_ring.c
// (GPL-2.0-or-later, used here under GPL-2.0), onto kestrel-rfl.

//! Virtqueues: the split and the packed ring of virtio 1.x (sections 2.7
//! and 2.8).
//!
//! A split queue is three parts in one DMA allocation of the device: the
//! descriptor table (where each buffer is and whether the device writes
//! it), the available ring (the driver's list of chains for the device)
//! and the used ring (the device's list of chains it is done with, and
//! how much it wrote). A packed queue (`VIRTIO_F_RING_PACKED`) is one ring
//! of descriptors that the driver makes available and the device marks
//! used in place, told apart by wrap counters, and two small areas where
//! each side says when it wants to hear from the other.
//!
//! [`Virtqueue::add_sgs`] puts a chain of buffers on the queue with a
//! token; [`Virtqueue::kick`] tells the device if it wants to know;
//! [`Virtqueue::get_buf`] takes a used chain back and returns its token
//! and length. With `VIRTIO_RING_F_EVENT_IDX` both sides say at which
//! index they next want an interrupt or a notification. With
//! `VIRTIO_RING_F_INDIRECT_DESC` a chain of more than one buffer takes a
//! single descriptor of the ring, which points to a table of its own.
//!
//! Where Kestrel differs from Linux:
//!
//! - Buffers are [`Sg`]s: ranges of [`Coherent`] allocations made for the
//!   device, not scatterlists of kernel memory mapped here. A driver that
//!   drops an allocation the device still holds only makes the device's
//!   access fault at the IOMMU, so the ring needs nothing unsafe.
//! - Tokens are `usize`s the driver chooses, where Linux takes a pointer.
//! - Each operation takes the queue's lock, where Linux leaves the
//!   locking to its callers; a callback must not capture its own queue
//!   (it gets it as its argument), or the queue is never freed.
//! - An indirect table is DMA memory of the device, allocated a page at a
//!   time; tables a chain is done with are kept for the next ones rather
//!   than freed, as Linux frees its `kmalloc`ed ones.
//! - Not here: in-order use, premapped buffers, notification data and
//!   per-buffer contexts.

use core::sync::atomic::{AtomicBool, Ordering, fence};

use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use super::feature;
use crate::dma::{Coherent, DmaAddress, DmaDevice, Mapped};
use crate::error::{EBUSY, EINVAL, EIO, ENOSPC, Result};
use crate::irq::IrqReturn;
use crate::isolation::{Slip, slip};
use crate::str::CStr;

/// This descriptor continues the chain in `next`.
const VRING_DESC_F_NEXT: u16 = 1;
/// The device writes this buffer (otherwise it reads it).
const VRING_DESC_F_WRITE: u16 = 2;
/// The buffer is a table of descriptors.
const VRING_DESC_F_INDIRECT: u16 = 4;
/// The driver does not want an interrupt when buffers are used.
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;
/// The device does not want a notification when buffers are added.
const VRING_USED_F_NO_NOTIFY: u16 = 1;

/// A packed descriptor's available and used bits.
const VRING_PACKED_DESC_F_AVAIL: u16 = 1 << 7;
const VRING_PACKED_DESC_F_USED: u16 = 1 << 15;
/// What a packed queue's event areas ask for: every event, none, or the
/// one at the index given.
const VRING_PACKED_EVENT_FLAG_ENABLE: u16 = 0;
const VRING_PACKED_EVENT_FLAG_DISABLE: u16 = 1;
const VRING_PACKED_EVENT_FLAG_DESC: u16 = 2;
/// The bit of an event index (and of `last_used_idx`) that holds the wrap
/// counter.
const VRING_PACKED_EVENT_F_WRAP_CTR: u16 = 15;

/// The largest queue either ring can describe.
const MAX_SIZE: u32 = 32768;

/// A descriptor, of either ring and of an indirect table.
const DESC_SIZE: usize = 16;

/// The smallest indirect table allocated: the DMA allocator's page.
const MIN_TABLE: usize = 4096;

/// What a queue calls when the device has used buffers. It runs in the
/// transport's interrupt handler and must not sleep.
pub type Callback = Arc<dyn Fn(&Virtqueue) + Send + Sync>;

/// How a queue tells the device about new buffers: false if it cannot
/// (the device is gone), which breaks the queue.
pub type Notify = Box<dyn Fn(&Virtqueue) -> bool + Send + Sync>;

/// One buffer of a chain: a range of a DMA allocation of the device.
#[derive(Clone, Copy, Debug)]
pub struct Sg {
    addr: DmaAddress,
    len: u32,
}

impl Sg {
    /// `len` bytes of `memory` from byte `offset`. `EINVAL` if they are
    /// empty, not all inside it, or 4 GiB or more.
    pub fn new<T: ?Sized>(memory: &Coherent<T>, offset: usize, len: usize) -> Result<Sg> {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if len == 0 || end > memory.size() {
            return Err(EINVAL);
        }
        Ok(Sg {
            addr: memory.dma_address() + offset as u64,
            len: u32::try_from(len).map_err(|_| EINVAL)?,
        })
    }

    /// `len` bytes from byte `offset` of a request's data, where
    /// [`Request::map_data`](crate::block::mq::Request::map_data) mapped
    /// it. `EINVAL` as [`Sg::new`].
    pub fn mapped(data: &Mapped, offset: usize, len: usize) -> Result<Sg> {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if len == 0 || end > data.size() {
            return Err(EINVAL);
        }
        Ok(Sg {
            addr: data.dma_address() + offset as u64,
            len: u32::try_from(len).map_err(|_| EINVAL)?,
        })
    }

    /// All of `memory`.
    pub fn whole<T: ?Sized>(memory: &Coherent<T>) -> Result<Sg> {
        Sg::new(memory, 0, memory.size())
    }

    /// As long, and where no device has memory: for [`Slip::WildAddress`].
    fn astray(&self) -> Sg {
        Sg {
            addr: 0x7000_0000,
            len: self.len,
        }
    }

    /// Its length in bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u32 {
        self.len
    }
}

/// Where the parts of a split ring of `num` entries are (Linux's
/// `vring_init` and `vring_size`), with the used ring aligned to `align`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    num: u16,
    avail: usize,
    used: usize,
    size: usize,
}

impl Layout {
    fn new(num: u16, align: usize) -> Layout {
        let entries = usize::from(num);
        let avail = DESC_SIZE * entries;
        // Flags, index, the ring and the used event.
        let used = (avail + 2 * (3 + entries)).next_multiple_of(align);
        Layout {
            num,
            avail,
            used,
            // Flags, index, the ring and the available event.
            size: used + 2 * 3 + 8 * entries,
        }
    }

    fn avail_flags(&self) -> usize {
        self.avail
    }

    fn avail_idx(&self) -> usize {
        self.avail + 2
    }

    fn avail_ring(&self, slot: u16) -> usize {
        self.avail + 4 + 2 * usize::from(slot)
    }

    /// The driver's `used_event`: after the available ring.
    fn used_event(&self) -> usize {
        self.avail_ring(self.num)
    }

    fn used_flags(&self) -> usize {
        self.used
    }

    fn used_idx(&self) -> usize {
        self.used + 2
    }

    fn used_elem(&self, slot: u16) -> usize {
        self.used + 4 + 8 * usize::from(slot)
    }

    /// The device's `avail_event`: after the used ring.
    fn avail_event(&self) -> usize {
        self.used_elem(self.num)
    }
}

/// Where the parts of a packed ring of `num` entries are: the
/// descriptors, then the driver's and the device's event areas (offset
/// and wrap counter, then flags), which Linux allocates apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedLayout {
    num: u16,
    driver: usize,
    device: usize,
    size: usize,
}

impl PackedLayout {
    fn new(num: u16) -> PackedLayout {
        let driver = DESC_SIZE * usize::from(num);
        PackedLayout {
            num,
            driver,
            device: driver + 4,
            size: driver + 8,
        }
    }
}

/// Which ring a queue is.
#[derive(Clone, Copy, Debug)]
enum Format {
    Split(Layout),
    Packed(PackedLayout),
}

/// Linux's `vring_need_event`: given the index the other side wants an
/// event at, and that ours moved from `old` to `new`, whether to send one.
fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

/// The driver's own record of a descriptor (Linux's
/// `vring_desc_extra`).
#[derive(Clone, Copy, Default)]
struct Extra {
    len: u32,
    flags: u16,
    /// The next free descriptor while this one is free; the next in the
    /// chain while it is in use.
    next: u16,
}

/// What a split queue keeps beside the shared part (Linux's
/// `vring_virtqueue_split`).
struct Split {
    /// Last written value of the available ring's flags.
    avail_flags_shadow: u16,
    /// Last written value of the available ring's index.
    avail_idx_shadow: u16,
}

/// What a packed queue keeps (Linux's `vring_virtqueue_packed`).
struct Packed {
    /// Where the next chain goes in the ring.
    next_avail_idx: u16,
    avail_wrap_counter: bool,
    /// The available and used bits a descriptor made available now gets.
    avail_used_flags: u16,
    /// Last written value of the driver's event flags.
    event_flags_shadow: u16,
    /// How many descriptors each chain takes, by its buffer ID.
    num: Vec<u16>,
    /// The last descriptor record of each chain, by its buffer ID.
    last: Vec<u16>,
}

enum Rings {
    Split(Split),
    Packed(Packed),
}

/// The queue's state, under its lock (Linux's `vring_virtqueue`).
struct State {
    /// Head of the free descriptor list (split) or buffer ID list
    /// (packed).
    free_head: u16,
    num_free: u16,
    /// Descriptors (packed) or chains (split) added since the last kick.
    num_added: u16,
    /// Where the driver has taken used buffers up to: the used ring's
    /// index (split), or the ring position with the wrap counter in bit
    /// 15 (packed).
    last_used_idx: u16,
    /// The token of each chain, by its head descriptor (split) or buffer
    /// ID (packed).
    tokens: Vec<Option<usize>>,
    /// The indirect table of each chain that has one, by the same index.
    tables: Vec<Option<Coherent<[u8]>>>,
    /// Indirect tables no chain uses, kept for the next ones.
    spare_tables: Vec<Coherent<[u8]>>,
    extra: Vec<Extra>,
    rings: Rings,
}

struct Vq {
    index: u16,
    name: &'static CStr,
    format: Format,
    ring: Coherent<[u8]>,
    /// The device's DMA, for indirect tables.
    dma: DmaDevice,
    /// `VIRTIO_RING_F_EVENT_IDX` was negotiated.
    event: bool,
    /// `VIRTIO_RING_F_INDIRECT_DESC` was negotiated.
    indirect: bool,
    /// The device made a mess of the ring, or is gone: nothing more is
    /// done with it.
    broken: AtomicBool,
    /// An interrupt came since callbacks were last enabled: a hint that
    /// the device will not send another before it is told.
    event_triggered: AtomicBool,
    callback: Option<Callback>,
    notify: Notify,
    state: crate::sync::SpinLock<State>,
}

/// A virtqueue (Linux's `struct virtqueue`). Cloning gives another handle
/// to the same queue.
#[derive(Clone)]
pub struct Virtqueue(Arc<Vq>);

/// Make a queue of `num` entries, for the device whose DMA is `dma` and
/// which negotiated `features` (Linux's `vring_create_virtqueue`): a
/// packed ring if `VIRTIO_F_RING_PACKED` was negotiated, otherwise a
/// split ring of `num` entries (a power of 2), or fewer if
/// `may_reduce_num` and memory is short, with the used ring aligned to
/// `align`.
#[allow(clippy::too_many_arguments)]
pub fn vring_create_virtqueue(
    index: u16,
    num: u32,
    align: usize,
    dma: &DmaDevice,
    features: u64,
    may_reduce_num: bool,
    notify: Notify,
    callback: Option<Callback>,
    name: &'static CStr,
) -> Result<Virtqueue> {
    let packed = features & 1 << feature::RING_PACKED != 0;
    if num == 0 || num > MAX_SIZE || !align.is_power_of_two() {
        return Err(EINVAL);
    }
    let (format, ring) = if packed {
        let layout = PackedLayout::new(num as u16);
        (Format::Packed(layout), dma.zeroed_slice::<u8>(layout.size)?)
    } else {
        if !num.is_power_of_two() {
            return Err(EINVAL);
        }
        let mut num = num as u16;
        loop {
            let layout = Layout::new(num, align);
            match dma.zeroed_slice::<u8>(layout.size) {
                Ok(ring) => break (Format::Split(layout), ring),
                Err(error) if !may_reduce_num || num == 1 => return Err(error),
                Err(_) => num /= 2,
            }
        }
    };
    let num = match format {
        Format::Split(layout) => layout.num,
        Format::Packed(layout) => layout.num,
    };
    let entries = usize::from(num);
    // The free list, which wraps (Linux's `vring_alloc_desc_extra`).
    let extra = (0..entries)
        .map(|index| Extra {
            next: ((index + 1) % entries) as u16,
            ..Extra::default()
        })
        .collect();
    let rings = if packed {
        Rings::Packed(Packed {
            next_avail_idx: 0,
            avail_wrap_counter: true,
            avail_used_flags: VRING_PACKED_DESC_F_AVAIL,
            event_flags_shadow: 0,
            num: vec![0; entries],
            last: vec![0; entries],
        })
    } else {
        Rings::Split(Split {
            avail_flags_shadow: 0,
            avail_idx_shadow: 0,
        })
    };
    let event = features & 1 << feature::RING_F_EVENT_IDX != 0;
    let vq = Virtqueue(Arc::new(Vq {
        index,
        name,
        format,
        ring,
        dma: dma.clone(),
        event,
        indirect: features & 1 << feature::RING_F_INDIRECT_DESC != 0,
        broken: AtomicBool::new(false),
        event_triggered: AtomicBool::new(false),
        callback,
        notify,
        state: crate::sync::SpinLock::__new(State {
            free_head: 0,
            num_free: num,
            num_added: 0,
            last_used_idx: if packed {
                1 << VRING_PACKED_EVENT_F_WRAP_CTR
            } else {
                0
            },
            tokens: vec![None; entries],
            tables: (0..entries).map(|_| None).collect(),
            spare_tables: Vec::new(),
            extra,
            rings,
        }),
    }));
    vq.vring_init(&mut vq.0.state.lock().rings);
    Ok(vq)
}

/// Drop the transport features the ring does not take from `features`
/// (Linux's `vring_transport_features`, less what Kestrel's ring lacks:
/// in-order use, notification data and platform ordering).
pub fn vring_transport_features(features: &mut u64) {
    for fbit in feature::TRANSPORT_F_START..feature::TRANSPORT_F_END {
        match fbit {
            feature::RING_F_INDIRECT_DESC
            | feature::RING_F_EVENT_IDX
            | feature::VERSION_1
            | feature::ACCESS_PLATFORM
            | feature::RING_PACKED => {}
            _ => *features &= !(1 << fbit),
        }
    }
}

/// Write descriptor `index` of the table `table` (a ring's or an indirect
/// one): address, length, then `tail`: the split ring's flags and next,
/// a packed indirect entry's buffer ID and flags, or a packed ring
/// descriptor's buffer ID alone, its flags being written apart, last.
fn write_desc<T: ?Sized>(table: &Coherent<T>, index: usize, addr: u64, len: u32, tail: &[u16]) {
    let mut bytes = [0; DESC_SIZE];
    bytes[..8].copy_from_slice(&addr.to_le_bytes());
    bytes[8..12].copy_from_slice(&len.to_le_bytes());
    for (n, half) in tail.iter().take(2).enumerate() {
        bytes[12 + 2 * n..14 + 2 * n].copy_from_slice(&half.to_le_bytes());
    }
    table
        .write_bytes(DESC_SIZE * index, &bytes[..12 + 2 * tail.len().min(2)])
        .expect("inside the descriptor table");
}

impl Virtqueue {
    /// Set the driver's side of the rings as they start (Linux's
    /// `virtqueue_vring_init_split` and `virtqueue_vring_init_packed`).
    fn vring_init(&self, rings: &mut Rings) {
        let callback = self.0.callback.is_some();
        match (rings, self.0.format) {
            (Rings::Split(split), Format::Split(layout)) => {
                split.avail_flags_shadow = 0;
                split.avail_idx_shadow = 0;
                // No callback? Tell the other side not to bother us.
                if !callback {
                    split.avail_flags_shadow |= VRING_AVAIL_F_NO_INTERRUPT;
                    if !self.0.event {
                        self.write16(layout.avail_flags(), split.avail_flags_shadow);
                    }
                }
            }
            (Rings::Packed(packed), Format::Packed(layout)) => {
                packed.next_avail_idx = 0;
                packed.avail_wrap_counter = true;
                packed.event_flags_shadow = 0;
                packed.avail_used_flags = VRING_PACKED_DESC_F_AVAIL;
                if !callback {
                    packed.event_flags_shadow = VRING_PACKED_EVENT_FLAG_DISABLE;
                    self.write16(layout.driver + 2, packed.event_flags_shadow);
                }
            }
            _ => unreachable!("the state matches the format"),
        }
    }

    /// Start the queue over, empty, once the transport has reset it and
    /// every chain is detached (Linux's `virtqueue_reset_split` and
    /// `virtqueue_reset_packed`). `EBUSY` if a chain is still on it: the
    /// driver added one meanwhile, and the queue is left as it is.
    pub(crate) fn reset(&self) -> Result {
        let mut state = self.0.state.lock();
        if state.tokens.iter().any(Option::is_some) {
            return Err(EBUSY);
        }
        match self.0.format {
            Format::Split(layout) => {
                // The indexes, flags and event indexes on both sides; the
                // rings' entries are not looked at past the indexes.
                for offset in [
                    layout.avail_flags(),
                    layout.avail_idx(),
                    layout.used_event(),
                    layout.used_flags(),
                    layout.used_idx(),
                    layout.avail_event(),
                ] {
                    self.write16(offset, 0);
                }
            }
            // Every descriptor's flags too, which say whose it is (see
            // `is_used_desc_packed`): the whole ring.
            Format::Packed(layout) => self
                .0
                .ring
                .write_bytes(0, &vec![0; layout.size])
                .expect("inside the ring"),
        }
        // Linux's `virtqueue_init`.
        state.num_free = self.num();
        state.last_used_idx = if self.is_packed() {
            1 << VRING_PACKED_EVENT_F_WRAP_CTR
        } else {
            0
        };
        state.num_added = 0;
        self.0.event_triggered.store(false, Ordering::Relaxed);
        self.vring_init(&mut state.rings);
        Ok(())
    }

    /// Whether `other` is a handle to the same queue.
    pub fn same(&self, other: &Virtqueue) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn write16(&self, offset: usize, value: u16) {
        self.0
            .ring
            .write_bytes(offset, &value.to_le_bytes())
            .expect("inside the ring");
    }

    fn read16(&self, offset: usize) -> u16 {
        let mut bytes = [0; 2];
        self.0
            .ring
            .read_bytes(offset, &mut bytes)
            .expect("inside the ring");
        u16::from_le_bytes(bytes)
    }

    fn read32(&self, offset: usize) -> u32 {
        let mut bytes = [0; 4];
        self.0
            .ring
            .read_bytes(offset, &mut bytes)
            .expect("inside the ring");
        u32::from_le_bytes(bytes)
    }

    fn num(&self) -> u16 {
        match self.0.format {
            Format::Split(layout) => layout.num,
            Format::Packed(layout) => layout.num,
        }
    }

    /// The device sent something we cannot make sense of: stop using the
    /// queue (Linux's `BAD_RING`).
    fn bad_ring(&self, what: core::fmt::Arguments<'_>) {
        crate::pr_err!(
            "{}: {}\n",
            self.0.name.to_str().unwrap_or("virtqueue"),
            what
        );
        self.0.broken.store(true, Ordering::Release);
    }

    /// An indirect table for `entries` descriptors: a spare one big
    /// enough, or a new one. `None` if there is no memory for one, and
    /// the chain goes in the ring itself (Linux's `alloc_indirect_*`,
    /// whose failure falls back on direct descriptors).
    fn take_table(&self, state: &mut State, entries: usize) -> Option<Coherent<[u8]>> {
        let len = DESC_SIZE * entries;
        if let Some(at) = state.spare_tables.iter().position(|t| t.size() >= len) {
            return Some(state.spare_tables.swap_remove(at));
        }
        self.0.dma.zeroed_slice::<u8>(len.max(MIN_TABLE)).ok()
    }

    /// Keep the table of a chain that is done for the next ones, as many
    /// as the queue has entries.
    fn give_table(&self, state: &mut State, table: Option<Coherent<[u8]>>) {
        if let Some(table) = table
            && state.spare_tables.len() < usize::from(self.num())
        {
            state.spare_tables.push(table);
        }
    }

    /// Put the chain `out` (the device reads them) then `inp` (it writes
    /// them) on the queue with `token`, which [`get_buf`](Self::get_buf)
    /// returns when the device is done (Linux's `virtqueue_add_sgs`).
    /// `ENOSPC` if there are not enough free descriptors, `EIO` if the
    /// queue is broken, `EINVAL` for an empty chain.
    pub fn add_sgs(&self, out: &[Sg], inp: &[Sg], token: usize) -> Result {
        if self.is_broken() {
            return Err(EIO);
        }
        let total = out.len() + inp.len();
        if total == 0 {
            return Err(EINVAL);
        }
        // Mistakes on purpose.
        let wild;
        let (out, inp) = match slip() {
            None => (out, inp),
            Some(Slip::Forget) => return Ok(()),
            Some(Slip::WildAddress) => {
                wild = [out, inp]
                    .concat()
                    .iter()
                    .map(Sg::astray)
                    .collect::<Vec<_>>();
                wild.split_at(out.len())
            }
        };
        let mut state = self.0.state.lock();
        // If the device supports indirect descriptor tables, and we have
        // multiple buffers, then go indirect.
        let table = if self.0.indirect && total > 1 && state.num_free > 0 {
            self.take_table(&mut state, total)
        } else {
            None
        };
        let result = match self.0.format {
            Format::Split(layout) => self.add_split(&mut state, layout, out, inp, token, table),
            Format::Packed(layout) => self.add_packed(&mut state, layout, out, inp, token, table),
        };
        let overflowing = state.num_added == u16::MAX;
        drop(state);
        match result {
            Err(ENOSPC) => {
                // For historical reasons Linux notifies here if there are
                // outgoing parts, so that the device services the ring;
                // only for the split ring.
                if matches!(self.0.format, Format::Split(_)) && !out.is_empty() {
                    self.notify();
                }
                Err(ENOSPC)
            }
            Err(error) => Err(error),
            Ok(()) => {
                // Very unlikely, but possible: kick before the count
                // wraps.
                if overflowing {
                    self.kick();
                }
                Ok(())
            }
        }
    }

    /// The buffers of a chain in order, each with whether the device
    /// writes it.
    fn chain<'a>(out: &'a [Sg], inp: &'a [Sg]) -> impl Iterator<Item = (usize, &'a Sg, bool)> {
        out.iter()
            .map(|sg| (sg, false))
            .chain(inp.iter().map(|sg| (sg, true)))
            .enumerate()
            .map(|(n, (sg, write))| (n, sg, write))
    }

    /// Linux's `virtqueue_add_split`.
    fn add_split(
        &self,
        state: &mut State,
        layout: Layout,
        out: &[Sg],
        inp: &[Sg],
        token: usize,
        table: Option<Coherent<[u8]>>,
    ) -> Result {
        let total = out.len() + inp.len();
        let descs_used = if table.is_some() { 1 } else { total };
        if usize::from(state.num_free) < descs_used {
            self.give_table(state, table);
            return Err(ENOSPC);
        }
        let head = state.free_head;
        if let Some(table) = &table {
            // The chain in its table, then one descriptor of the ring for
            // the table.
            for (n, sg, write) in Self::chain(out, inp) {
                let mut flags = if write { VRING_DESC_F_WRITE } else { 0 };
                if n + 1 != total {
                    flags |= VRING_DESC_F_NEXT;
                }
                write_desc(table, n, sg.addr, sg.len, &[flags, (n + 1) as u16]);
            }
            let len = (DESC_SIZE * total) as u32;
            let extra = &mut state.extra[usize::from(head)];
            extra.len = len;
            extra.flags = VRING_DESC_F_INDIRECT;
            let next = extra.next;
            write_desc(
                &self.0.ring,
                usize::from(head),
                table.dma_address(),
                len,
                &[VRING_DESC_F_INDIRECT, next],
            );
            state.free_head = next;
        } else {
            let mut i = head;
            for (n, sg, write) in Self::chain(out, inp) {
                let mut flags = if write { VRING_DESC_F_WRITE } else { 0 };
                if n + 1 != total {
                    flags |= VRING_DESC_F_NEXT;
                }
                let extra = &mut state.extra[usize::from(i)];
                extra.len = sg.len;
                extra.flags = flags;
                let next = extra.next;
                write_desc(
                    &self.0.ring,
                    usize::from(i),
                    sg.addr,
                    sg.len,
                    &[flags, next],
                );
                i = next;
            }
            state.free_head = i;
        }
        state.num_free -= descs_used as u16;
        state.tokens[usize::from(head)] = Some(token);
        state.tables[usize::from(head)] = table;
        let Rings::Split(split) = &mut state.rings else {
            unreachable!("a split queue's state");
        };
        // Into the available ring, but the index is not moved until the
        // descriptors and the entry are visible to the device.
        let slot = split.avail_idx_shadow & (layout.num - 1);
        self.write16(layout.avail_ring(slot), head);
        crate::dma::dma_wmb();
        split.avail_idx_shadow = split.avail_idx_shadow.wrapping_add(1);
        self.write16(layout.avail_idx(), split.avail_idx_shadow);
        state.num_added = state.num_added.wrapping_add(1);
        Ok(())
    }

    /// Linux's `virtqueue_add_packed` and `virtqueue_add_indirect_packed`.
    fn add_packed(
        &self,
        state: &mut State,
        layout: PackedLayout,
        out: &[Sg],
        inp: &[Sg],
        token: usize,
        table: Option<Coherent<[u8]>>,
    ) -> Result {
        let total = out.len() + inp.len();
        let descs_used = if table.is_some() { 1 } else { total };
        if usize::from(state.num_free) < descs_used {
            self.give_table(state, table);
            return Err(ENOSPC);
        }
        let id = state.free_head;
        let Rings::Packed(packed) = &mut state.rings else {
            unreachable!("a packed queue's state");
        };
        let head = packed.next_avail_idx;
        let head_flags;
        let mut last = id;
        if let Some(table) = &table {
            for (n, sg, write) in Self::chain(out, inp) {
                let flags = if write { VRING_DESC_F_WRITE } else { 0 };
                write_desc(table, n, sg.addr, sg.len, &[0, flags]);
            }
            write_desc(
                &self.0.ring,
                usize::from(head),
                table.dma_address(),
                (DESC_SIZE * total) as u32,
                &[id],
            );
            head_flags = VRING_DESC_F_INDIRECT | packed.avail_used_flags;
            let mut next = head + 1;
            if next >= layout.num {
                next = 0;
                packed.avail_wrap_counter ^= true;
                packed.avail_used_flags ^= VRING_PACKED_DESC_F_AVAIL | VRING_PACKED_DESC_F_USED;
            }
            packed.next_avail_idx = next;
            state.free_head = state.extra[usize::from(id)].next;
        } else {
            let mut i = head;
            let mut curr = id;
            let mut first_flags = 0;
            for (n, sg, write) in Self::chain(out, inp) {
                let mut flags = packed.avail_used_flags;
                if n + 1 != total {
                    flags |= VRING_DESC_F_NEXT;
                }
                if write {
                    flags |= VRING_DESC_F_WRITE;
                }
                write_desc(&self.0.ring, usize::from(i), sg.addr, sg.len, &[id]);
                if i == head {
                    first_flags = flags;
                } else {
                    self.write16(DESC_SIZE * usize::from(i) + 14, flags);
                }
                let extra = &mut state.extra[usize::from(curr)];
                extra.len = sg.len;
                extra.flags = flags;
                last = curr;
                curr = extra.next;
                i += 1;
                if i >= layout.num {
                    i = 0;
                    packed.avail_used_flags ^= VRING_PACKED_DESC_F_AVAIL | VRING_PACKED_DESC_F_USED;
                }
            }
            if i <= head {
                packed.avail_wrap_counter ^= true;
            }
            head_flags = first_flags;
            packed.next_avail_idx = i;
            state.free_head = curr;
        }
        packed.num[usize::from(id)] = descs_used as u16;
        packed.last[usize::from(id)] = last;
        state.num_free -= descs_used as u16;
        state.tokens[usize::from(id)] = Some(token);
        state.tables[usize::from(id)] = table;
        // A driver must not make the first descriptor of the chain
        // available before all the others are.
        crate::dma::dma_wmb();
        self.write16(DESC_SIZE * usize::from(head) + 14, head_flags);
        state.num_added = state.num_added.wrapping_add(descs_used as u16);
        Ok(())
    }

    /// Whether the device wants to hear about the chains added since the
    /// last call (Linux's `virtqueue_kick_prepare`); then
    /// [`notify`](Self::notify) it.
    pub fn kick_prepare(&self) -> bool {
        let mut state = self.0.state.lock();
        // The new entries must be visible before the event is read.
        fence(Ordering::SeqCst);
        let num_added = core::mem::take(&mut state.num_added);
        match (&state.rings, self.0.format) {
            (Rings::Split(split), Format::Split(layout)) => {
                let new = split.avail_idx_shadow;
                let old = new.wrapping_sub(num_added);
                if self.0.event {
                    need_event(self.read16(layout.avail_event()), new, old)
                } else {
                    self.read16(layout.used_flags()) & VRING_USED_F_NO_NOTIFY == 0
                }
            }
            (Rings::Packed(packed), Format::Packed(layout)) => {
                let new = packed.next_avail_idx;
                let old = new.wrapping_sub(num_added);
                // Offset and flags, read together.
                let snapshot = self.read32(layout.device);
                let (off_wrap, flags) = (snapshot as u16, (snapshot >> 16) as u16);
                if flags != VRING_PACKED_EVENT_FLAG_DESC {
                    return flags != VRING_PACKED_EVENT_FLAG_DISABLE;
                }
                let wrap_counter = off_wrap >> VRING_PACKED_EVENT_F_WRAP_CTR != 0;
                let mut event_idx = off_wrap & !(1 << VRING_PACKED_EVENT_F_WRAP_CTR);
                if wrap_counter != packed.avail_wrap_counter {
                    event_idx = event_idx.wrapping_sub(layout.num);
                }
                need_event(event_idx, new, old)
            }
            _ => unreachable!("the state matches the format"),
        }
    }

    /// Tell the device about new buffers (Linux's `virtqueue_notify`).
    /// False if the queue is or becomes broken.
    pub fn notify(&self) -> bool {
        if self.is_broken() {
            return false;
        }
        if !(self.0.notify)(self) {
            self.0.broken.store(true, Ordering::Release);
            return false;
        }
        true
    }

    /// [`kick_prepare`](Self::kick_prepare), then
    /// [`notify`](Self::notify) if needed (Linux's `virtqueue_kick`).
    /// False if the notification failed.
    pub fn kick(&self) -> bool {
        if self.kick_prepare() {
            return self.notify();
        }
        true
    }

    /// Put chain `head` back on the free list (Linux's
    /// `detach_buf_split`).
    fn detach_buf_split(&self, state: &mut State, head: u16) {
        let mut i = head;
        // A chain is at most the whole table long; one with an indirect
        // table takes one descriptor.
        for _ in 0..self.num() {
            let extra = state.extra[usize::from(i)];
            state.num_free += 1;
            if extra.flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            i = extra.next;
        }
        state.extra[usize::from(i)].next = state.free_head;
        state.free_head = head;
        let table = state.tables[usize::from(head)].take();
        self.give_table(state, table);
    }

    /// Put buffer ID `id` back on the free list (Linux's
    /// `detach_buf_packed`).
    fn detach_buf_packed(&self, state: &mut State, id: u16) {
        let Rings::Packed(packed) = &state.rings else {
            unreachable!("a packed queue's state");
        };
        let (last, num) = (packed.last[usize::from(id)], packed.num[usize::from(id)]);
        state.extra[usize::from(last)].next = state.free_head;
        state.free_head = id;
        state.num_free += num;
        let table = state.tables[usize::from(id)].take();
        self.give_table(state, table);
    }

    /// Whether the packed ring's descriptor `idx` is used, for the wrap
    /// counter given (Linux's `is_used_desc_packed`).
    fn is_used_desc_packed(&self, idx: u16, used_wrap_counter: bool) -> bool {
        let flags = self.read16(DESC_SIZE * usize::from(idx) + 14);
        let avail = flags & VRING_PACKED_DESC_F_AVAIL != 0;
        let used = flags & VRING_PACKED_DESC_F_USED != 0;
        avail == used && used == used_wrap_counter
    }

    /// Whether the packed ring has a used chain at `off_wrap`, a
    /// position with the wrap counter in bit 15 (Linux's
    /// `virtqueue_poll_packed`).
    fn poll_packed(&self, off_wrap: u16) -> bool {
        let wrap_counter = off_wrap >> VRING_PACKED_EVENT_F_WRAP_CTR != 0;
        let used_idx = off_wrap & !(1 << VRING_PACKED_EVENT_F_WRAP_CTR);
        used_idx < self.num() && self.is_used_desc_packed(used_idx, wrap_counter)
    }

    fn more_used(&self, state: &State) -> bool {
        match self.0.format {
            Format::Split(layout) => state.last_used_idx != self.read16(layout.used_idx()),
            Format::Packed(_) => self.poll_packed(state.last_used_idx),
        }
    }

    /// The next chain the device is done with: its token and how many
    /// bytes the device wrote into it (Linux's `virtqueue_get_buf`).
    pub fn get_buf(&self) -> Option<(usize, u32)> {
        if self.is_broken() {
            return None;
        }
        let mut state = self.0.state.lock();
        if !self.more_used(&state) {
            return None;
        }
        // Only read the used entry once the index says it is there.
        crate::dma::dma_rmb();
        let num = self.num();
        let last_used_idx = state.last_used_idx;
        let (id, len, last_used, wrap) = match self.0.format {
            Format::Split(layout) => {
                let slot = last_used_idx & (num - 1);
                let id = self.read32(layout.used_elem(slot));
                let len = self.read32(layout.used_elem(slot) + 4);
                (id, len, 0, false)
            }
            Format::Packed(_) => {
                let wrap = last_used_idx >> VRING_PACKED_EVENT_F_WRAP_CTR != 0;
                let last_used = last_used_idx & !(1 << VRING_PACKED_EVENT_F_WRAP_CTR);
                let at = DESC_SIZE * usize::from(last_used);
                let id = u32::from(self.read16(at + 12));
                let len = self.read32(at + 8);
                (id, len, last_used, wrap)
            }
        };
        if id >= u32::from(num) {
            drop(state);
            self.bad_ring(format_args!("id {id} out of range"));
            return None;
        }
        let Some(token) = state.tokens[id as usize].take() else {
            drop(state);
            self.bad_ring(format_args!("id {id} is not a head!"));
            return None;
        };
        match self.0.format {
            Format::Split(layout) => {
                self.detach_buf_split(&mut state, id as u16);
                state.last_used_idx = last_used_idx.wrapping_add(1);
                // If we want an interrupt for the next entry, say so, and
                // make the write visible before the next read of the used
                // index.
                let Rings::Split(split) = &state.rings else {
                    unreachable!("a split queue's state");
                };
                if split.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT == 0 {
                    self.write16(layout.used_event(), state.last_used_idx);
                    fence(Ordering::SeqCst);
                }
            }
            Format::Packed(layout) => {
                self.detach_buf_packed(&mut state, id as u16);
                // Linux's `update_last_used_idx_packed`.
                let Rings::Packed(packed) = &state.rings else {
                    unreachable!("a packed queue's state");
                };
                let mut last_used = last_used + packed.num[id as usize];
                let mut wrap = wrap;
                if last_used >= num {
                    last_used -= num;
                    wrap ^= true;
                }
                let event_desc = packed.event_flags_shadow == VRING_PACKED_EVENT_FLAG_DESC;
                state.last_used_idx = last_used | u16::from(wrap) << VRING_PACKED_EVENT_F_WRAP_CTR;
                if event_desc {
                    self.write16(layout.driver, state.last_used_idx);
                    fence(Ordering::SeqCst);
                }
            }
        }
        Some((token, len))
    }

    /// Ask the device not to interrupt for this queue; a hint only
    /// (Linux's `virtqueue_disable_cb`).
    pub fn disable_cb(&self) {
        let mut state = self.0.state.lock();
        // If the device already sent an event it will not send another:
        // nothing to write.
        let triggered = self.0.event_triggered.load(Ordering::Relaxed);
        match (&mut state.rings, self.0.format) {
            (Rings::Split(split), Format::Split(layout)) => {
                if split.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
                    return;
                }
                split.avail_flags_shadow |= VRING_AVAIL_F_NO_INTERRUPT;
                if triggered {
                    return;
                }
                if self.0.event {
                    self.write16(layout.used_event(), 0);
                } else {
                    self.write16(layout.avail_flags(), split.avail_flags_shadow);
                }
            }
            (Rings::Packed(packed), Format::Packed(layout)) => {
                if packed.event_flags_shadow == VRING_PACKED_EVENT_FLAG_DISABLE {
                    return;
                }
                packed.event_flags_shadow = VRING_PACKED_EVENT_FLAG_DISABLE;
                if !triggered {
                    self.write16(layout.driver + 2, packed.event_flags_shadow);
                }
            }
            _ => unreachable!("the state matches the format"),
        }
    }

    /// Turn the packed ring's driver events back on, if they are off
    /// (the end of Linux's `virtqueue_enable_cb_*_packed`).
    fn enable_events_packed(&self, packed: &mut Packed, layout: PackedLayout) {
        if packed.event_flags_shadow == VRING_PACKED_EVENT_FLAG_DISABLE {
            packed.event_flags_shadow = if self.0.event {
                VRING_PACKED_EVENT_FLAG_DESC
            } else {
                VRING_PACKED_EVENT_FLAG_ENABLE
            };
            self.write16(layout.driver + 2, packed.event_flags_shadow);
        }
    }

    /// Ask for interrupts again; returns the index to pass to
    /// [`poll`](Self::poll) to see whether buffers came meanwhile
    /// (Linux's `virtqueue_enable_cb_prepare`).
    pub fn enable_cb_prepare(&self) -> u16 {
        self.0.event_triggered.store(false, Ordering::Relaxed);
        let mut state = self.0.state.lock();
        let last = state.last_used_idx;
        match (&mut state.rings, self.0.format) {
            (Rings::Split(split), Format::Split(layout)) => {
                if split.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
                    split.avail_flags_shadow &= !VRING_AVAIL_F_NO_INTERRUPT;
                    if !self.0.event {
                        self.write16(layout.avail_flags(), split.avail_flags_shadow);
                    }
                }
                self.write16(layout.used_event(), last);
            }
            (Rings::Packed(packed), Format::Packed(layout)) => {
                if self.0.event {
                    // The offset and wrap counter before the flags.
                    self.write16(layout.driver, last);
                    crate::dma::dma_wmb();
                }
                self.enable_events_packed(packed, layout);
            }
            _ => unreachable!("the state matches the format"),
        }
        last
    }

    /// Whether the device used buffers since
    /// [`enable_cb_prepare`](Self::enable_cb_prepare) returned
    /// `last_used_idx` (Linux's `virtqueue_poll`).
    pub fn poll(&self, last_used_idx: u16) -> bool {
        if self.is_broken() {
            return false;
        }
        fence(Ordering::SeqCst);
        match self.0.format {
            Format::Split(layout) => last_used_idx != self.read16(layout.used_idx()),
            Format::Packed(_) => self.poll_packed(last_used_idx),
        }
    }

    /// Ask for interrupts again; false if buffers came meanwhile, which
    /// the caller should then take (Linux's `virtqueue_enable_cb`).
    pub fn enable_cb(&self) -> bool {
        let last = self.enable_cb_prepare();
        !self.poll(last)
    }

    /// As [`enable_cb`](Self::enable_cb), but ask for the interrupt only
    /// once most of the outstanding buffers are used (Linux's
    /// `virtqueue_enable_cb_delayed`).
    pub fn enable_cb_delayed(&self) -> bool {
        if self.is_broken() {
            return true;
        }
        self.0.event_triggered.store(false, Ordering::Relaxed);
        let mut state = self.0.state.lock();
        let (last_used_idx, num_free) = (state.last_used_idx, state.num_free);
        match (&mut state.rings, self.0.format) {
            (Rings::Split(split), Format::Split(layout)) => {
                if split.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
                    split.avail_flags_shadow &= !VRING_AVAIL_F_NO_INTERRUPT;
                    if !self.0.event {
                        self.write16(layout.avail_flags(), split.avail_flags_shadow);
                    }
                }
                let outstanding = split.avail_idx_shadow.wrapping_sub(last_used_idx);
                let bufs = (u32::from(outstanding) * 3 / 4) as u16;
                self.write16(layout.used_event(), last_used_idx.wrapping_add(bufs));
                fence(Ordering::SeqCst);
                self.read16(layout.used_idx()).wrapping_sub(last_used_idx) <= bufs
            }
            (Rings::Packed(packed), Format::Packed(layout)) => {
                if self.0.event {
                    let bufs = (u32::from(layout.num - num_free) * 3 / 4) as u16;
                    let mut wrap = last_used_idx >> VRING_PACKED_EVENT_F_WRAP_CTR;
                    let mut used_idx =
                        (last_used_idx & !(1 << VRING_PACKED_EVENT_F_WRAP_CTR)) + bufs;
                    if used_idx >= layout.num {
                        used_idx -= layout.num;
                        wrap ^= 1;
                    }
                    self.write16(
                        layout.driver,
                        used_idx | wrap << VRING_PACKED_EVENT_F_WRAP_CTR,
                    );
                    crate::dma::dma_wmb();
                }
                self.enable_events_packed(packed, layout);
                // The event area before the check for more used buffers.
                fence(Ordering::SeqCst);
                !self.poll_packed(last_used_idx)
            }
            _ => unreachable!("the state matches the format"),
        }
    }

    /// Take back a chain the device never used, after the device was
    /// reset (Linux's `virtqueue_detach_unused_buf`). `None` once there
    /// are none.
    pub fn detach_unused_buf(&self) -> Option<usize> {
        let mut state = self.0.state.lock();
        let head = state.tokens.iter().position(Option::is_some)?;
        let token = state.tokens[head].take();
        match self.0.format {
            Format::Split(layout) => {
                self.detach_buf_split(&mut state, head as u16);
                let Rings::Split(split) = &mut state.rings else {
                    unreachable!("a split queue's state");
                };
                split.avail_idx_shadow = split.avail_idx_shadow.wrapping_sub(1);
                let shadow = split.avail_idx_shadow;
                self.write16(layout.avail_idx(), shadow);
            }
            Format::Packed(_) => self.detach_buf_packed(&mut state, head as u16),
        }
        token
    }

    /// The transport's interrupt for this queue (Linux's
    /// `vring_interrupt`): `None` if there was nothing for it.
    pub fn interrupt(&self) -> IrqReturn {
        if !self.more_used(&self.0.state.lock()) {
            return IrqReturn::None;
        }
        if self.is_broken() {
            return IrqReturn::Handled;
        }
        // Just a hint, so racing with the driver is harmless.
        if self.0.event {
            self.0.event_triggered.store(true, Ordering::Relaxed);
        }
        if let Some(callback) = &self.0.callback {
            callback(self);
        }
        IrqReturn::Handled
    }

    /// Stop using the queue: the device is gone or being reset (Linux's
    /// `virtio_break_device`, for one queue).
    pub fn break_queue(&self) {
        self.0.broken.store(true, Ordering::Release);
    }

    /// Whether the queue is broken (`virtqueue_is_broken`).
    pub fn is_broken(&self) -> bool {
        self.0.broken.load(Ordering::Acquire)
    }

    /// The queue's index on its device.
    pub fn index(&self) -> u16 {
        self.0.index
    }

    /// Its name.
    pub fn name(&self) -> &'static CStr {
        self.0.name
    }

    /// How many entries it has (`virtqueue_get_vring_size`).
    pub fn vring_size(&self) -> u32 {
        u32::from(self.num())
    }

    /// How many descriptors are free.
    pub fn num_free(&self) -> u32 {
        u32::from(self.0.state.lock().num_free)
    }

    /// Whether it is a packed ring.
    pub fn is_packed(&self) -> bool {
        matches!(self.0.format, Format::Packed(_))
    }

    /// Where the device finds the descriptors
    /// (`virtqueue_get_desc_addr`).
    pub fn desc_addr(&self) -> DmaAddress {
        self.0.ring.dma_address()
    }

    /// Where it finds the driver's area: the available ring, or the
    /// packed ring's driver events (`virtqueue_get_avail_addr`).
    pub fn avail_addr(&self) -> DmaAddress {
        let offset = match self.0.format {
            Format::Split(layout) => layout.avail,
            Format::Packed(layout) => layout.driver,
        };
        self.0.ring.dma_address() + offset as u64
    }

    /// Where it finds the device's area: the used ring, or the packed
    /// ring's device events (`virtqueue_get_used_addr`).
    pub fn used_addr(&self) -> DmaAddress {
        let offset = match self.0.format {
            Format::Split(layout) => layout.used,
            Format::Packed(layout) => layout.device,
        };
        self.0.ring.dma_address() + offset as u64
    }
}

#[cfg(test)]
pub(crate) fn layout_of(num: u16, align: usize) -> (usize, usize, usize) {
    let layout = Layout::new(num, align);
    (layout.avail, layout.used, layout.size)
}

#[cfg(test)]
pub(crate) fn need_event_for_test(event: u16, new: u16, old: u16) -> bool {
    need_event(event, new, old)
}
