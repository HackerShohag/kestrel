// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2007 Rusty Russell IBM Corporation

// Translated in part (the split ring) from Linux 7.3.5's
// drivers/virtio/virtio_ring.c (GPL-2.0-or-later, used here under
// GPL-2.0), onto kestrel-rfl.

//! Virtqueues: the split ring of virtio 1.0 (section 2.7).
//!
//! A queue is three parts in one DMA allocation of the device: the
//! descriptor table (where each buffer is and whether the device writes
//! it), the available ring (the driver's list of chains for the device)
//! and the used ring (the device's list of chains it is done with, and
//! how much it wrote). [`Virtqueue::add_sgs`] puts a chain of buffers on
//! the available ring with a token; [`Virtqueue::kick`] tells the device
//! if it wants to know; [`Virtqueue::get_buf`] takes a used chain back and
//! returns its token and length. With `VIRTIO_RING_F_EVENT_IDX` both
//! sides say at which index they next want an interrupt or a
//! notification.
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
//! - Not here: the packed ring, indirect descriptors, in-order use,
//!   premapped buffers, notification data, resizing and resetting a
//!   queue.

use core::sync::atomic::{AtomicBool, Ordering, fence};

use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use super::feature;
use crate::dma::{Coherent, DmaAddress, DmaDevice};
use crate::error::{EINVAL, EIO, ENOSPC, Result};
use crate::irq::IrqReturn;
use crate::str::CStr;

/// This descriptor continues the chain in `next`.
const VRING_DESC_F_NEXT: u16 = 1;
/// The device writes this buffer (otherwise it reads it).
const VRING_DESC_F_WRITE: u16 = 2;
/// The driver does not want an interrupt when buffers are used.
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;
/// The device does not want a notification when buffers are added.
const VRING_USED_F_NO_NOTIFY: u16 = 1;

/// The largest queue the split ring can describe.
const MAX_SIZE: u32 = 32768;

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

    /// All of `memory`.
    pub fn whole<T: ?Sized>(memory: &Coherent<T>) -> Result<Sg> {
        Sg::new(memory, 0, memory.size())
    }

    /// Its length in bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u32 {
        self.len
    }
}

/// Where the parts of a ring of `num` entries are (Linux's `vring_init`
/// and `vring_size`), with the used ring aligned to `align`.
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
        let avail = 16 * entries;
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

    fn desc(&self, index: u16) -> usize {
        16 * usize::from(index)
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

/// The queue's state, under its lock (Linux's `vring_virtqueue` and
/// `vring_virtqueue_split`).
struct Split {
    /// Last written value of the available ring's flags.
    avail_flags_shadow: u16,
    /// Last written value of the available ring's index.
    avail_idx_shadow: u16,
    /// Head of the free descriptor list.
    free_head: u16,
    num_free: u16,
    /// Chains added since the last kick.
    num_added: u16,
    /// The used ring's index as far as the driver has taken buffers.
    last_used_idx: u16,
    /// The token of each chain, by its head descriptor.
    tokens: Vec<Option<usize>>,
    extra: Vec<Extra>,
}

struct Vq {
    index: u16,
    name: &'static CStr,
    layout: Layout,
    ring: Coherent<[u8]>,
    /// `VIRTIO_RING_F_EVENT_IDX` was negotiated.
    event: bool,
    /// The device made a mess of the ring, or is gone: nothing more is
    /// done with it.
    broken: AtomicBool,
    /// An interrupt came since callbacks were last enabled: a hint that
    /// the device will not send another before it is told.
    event_triggered: AtomicBool,
    callback: Option<Callback>,
    notify: Notify,
    state: crate::sync::SpinLock<Split>,
}

/// A virtqueue (Linux's `struct virtqueue`). Cloning gives another handle
/// to the same queue.
#[derive(Clone)]
pub struct Virtqueue(Arc<Vq>);

/// Make a queue of `num` entries (a power of 2), or fewer if
/// `may_reduce_num` and memory is short, for the device whose DMA is
/// `dma` and which negotiated `features` (Linux's
/// `vring_create_virtqueue`, split ring). The used ring is aligned to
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
    if num == 0 || !num.is_power_of_two() || num > MAX_SIZE || !align.is_power_of_two() {
        return Err(EINVAL);
    }
    let mut num = num as u16;
    let (layout, ring) = loop {
        let layout = Layout::new(num, align);
        match dma.zeroed_slice::<u8>(layout.size) {
            Ok(ring) => break (layout, ring),
            Err(error) if !may_reduce_num || num == 1 => return Err(error),
            Err(_) => num /= 2,
        }
    };
    let event = features & 1 << feature::RING_F_EVENT_IDX != 0;
    let entries = usize::from(num);
    let extra = (0..entries)
        .map(|index| Extra {
            next: (index + 1) as u16,
            ..Extra::default()
        })
        .collect();
    let vq = Virtqueue(Arc::new(Vq {
        index,
        name,
        layout,
        ring,
        event,
        broken: AtomicBool::new(false),
        event_triggered: AtomicBool::new(false),
        callback,
        notify,
        state: crate::sync::SpinLock::__new(Split {
            avail_flags_shadow: 0,
            avail_idx_shadow: 0,
            free_head: 0,
            num_free: num,
            num_added: 0,
            last_used_idx: 0,
            tokens: vec![None; entries],
            extra,
        }),
    }));
    // No callback? Tell the other side not to bother us.
    if vq.0.callback.is_none() {
        let mut state = vq.0.state.lock();
        state.avail_flags_shadow |= VRING_AVAIL_F_NO_INTERRUPT;
        if !event {
            vq.write16(layout.avail_flags(), state.avail_flags_shadow);
        }
    }
    Ok(vq)
}

/// Drop the transport features the ring does not take from `features`
/// (Linux's `vring_transport_features`, less what Kestrel's ring lacks:
/// indirect descriptors, the packed ring, in-order use, notification
/// data and platform ordering).
pub fn vring_transport_features(features: &mut u64) {
    for fbit in feature::TRANSPORT_F_START..feature::TRANSPORT_F_END {
        match fbit {
            feature::RING_F_EVENT_IDX | feature::VERSION_1 | feature::ACCESS_PLATFORM => {}
            _ => *features &= !(1 << fbit),
        }
    }
}

impl Virtqueue {
    fn write16(&self, offset: usize, value: u16) {
        self.0
            .ring
            .write_bytes(offset, &value.to_le_bytes())
            .expect("inside the ring");
    }

    fn write32(&self, offset: usize, value: u32) {
        self.0
            .ring
            .write_bytes(offset, &value.to_le_bytes())
            .expect("inside the ring");
    }

    fn write64(&self, offset: usize, value: u64) {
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

    fn used_idx(&self) -> u16 {
        self.read16(self.0.layout.used_idx())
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
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        if usize::from(state.num_free) < total {
            drop(state);
            // For historical reasons Linux notifies here if there are
            // outgoing parts, so that the device services the ring.
            if !out.is_empty() {
                self.notify();
            }
            return Err(ENOSPC);
        }
        let head = state.free_head;
        let mut i = head;
        for (n, sg) in out.iter().chain(inp).enumerate() {
            let mut flags = if n < out.len() { 0 } else { VRING_DESC_F_WRITE };
            if n + 1 != total {
                flags |= VRING_DESC_F_NEXT;
            }
            let at = layout.desc(i);
            self.write64(at, sg.addr);
            self.write32(at + 8, sg.len);
            self.write16(at + 12, flags);
            let extra = &mut state.extra[usize::from(i)];
            extra.len = sg.len;
            extra.flags = flags;
            let next = extra.next;
            self.write16(at + 14, next);
            i = next;
        }
        state.num_free -= total as u16;
        state.free_head = i;
        state.tokens[usize::from(head)] = Some(token);
        // Into the available ring, but the index is not moved until the
        // descriptors and the entry are visible to the device.
        let slot = state.avail_idx_shadow & (layout.num - 1);
        self.write16(layout.avail_ring(slot), head);
        crate::dma::dma_wmb();
        state.avail_idx_shadow = state.avail_idx_shadow.wrapping_add(1);
        self.write16(layout.avail_idx(), state.avail_idx_shadow);
        state.num_added = state.num_added.wrapping_add(1);
        let overflowing = state.num_added == u16::MAX;
        drop(state);
        // Very unlikely, but possible: kick before the count wraps.
        if overflowing {
            self.kick();
        }
        Ok(())
    }

    /// Whether the device wants to hear about the chains added since the
    /// last call (Linux's `virtqueue_kick_prepare`); then
    /// [`notify`](Self::notify) it.
    pub fn kick_prepare(&self) -> bool {
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        // The new entries must be visible before the event is read.
        fence(Ordering::SeqCst);
        let new = state.avail_idx_shadow;
        let old = new.wrapping_sub(state.num_added);
        state.num_added = 0;
        if self.0.event {
            need_event(self.read16(layout.avail_event()), new, old)
        } else {
            self.read16(layout.used_flags()) & VRING_USED_F_NO_NOTIFY == 0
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
    fn detach_buf(&self, state: &mut Split, head: u16) {
        let mut i = head;
        // A chain is at most the whole table long.
        for _ in 0..self.0.layout.num {
            let extra = state.extra[usize::from(i)];
            state.num_free += 1;
            if extra.flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            i = extra.next;
        }
        state.extra[usize::from(i)].next = state.free_head;
        state.free_head = head;
    }

    fn more_used(&self, state: &Split) -> bool {
        state.last_used_idx != self.used_idx()
    }

    /// The next chain the device is done with: its token and how many
    /// bytes the device wrote into it (Linux's `virtqueue_get_buf`).
    pub fn get_buf(&self) -> Option<(usize, u32)> {
        if self.is_broken() {
            return None;
        }
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        if !self.more_used(&state) {
            return None;
        }
        // Only read the used entry once the index says it is there.
        crate::dma::dma_rmb();
        let slot = state.last_used_idx & (layout.num - 1);
        let id = self.read32(layout.used_elem(slot));
        let len = self.read32(layout.used_elem(slot) + 4);
        if id >= u32::from(layout.num) {
            drop(state);
            self.bad_ring(format_args!("id {id} out of range"));
            return None;
        }
        let Some(token) = state.tokens[id as usize].take() else {
            drop(state);
            self.bad_ring(format_args!("id {id} is not a head!"));
            return None;
        };
        self.detach_buf(&mut state, id as u16);
        state.last_used_idx = state.last_used_idx.wrapping_add(1);
        // If we want an interrupt for the next entry, say so, and make
        // the write visible before the next read of the used index.
        if state.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT == 0 {
            self.write16(layout.used_event(), state.last_used_idx);
            fence(Ordering::SeqCst);
        }
        Some((token, len))
    }

    /// Ask the device not to interrupt for this queue; a hint only
    /// (Linux's `virtqueue_disable_cb`).
    pub fn disable_cb(&self) {
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        if state.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
            return;
        }
        state.avail_flags_shadow |= VRING_AVAIL_F_NO_INTERRUPT;
        // If the device already sent an event it will not send another:
        // nothing to write.
        if self.0.event_triggered.load(Ordering::Relaxed) {
            return;
        }
        if self.0.event {
            self.write16(layout.used_event(), 0);
        } else {
            self.write16(layout.avail_flags(), state.avail_flags_shadow);
        }
    }

    /// Ask for interrupts again; returns the index to pass to
    /// [`poll`](Self::poll) to see whether buffers came meanwhile
    /// (Linux's `virtqueue_enable_cb_prepare`).
    pub fn enable_cb_prepare(&self) -> u16 {
        self.0.event_triggered.store(false, Ordering::Relaxed);
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        if state.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
            state.avail_flags_shadow &= !VRING_AVAIL_F_NO_INTERRUPT;
            if !self.0.event {
                self.write16(layout.avail_flags(), state.avail_flags_shadow);
            }
        }
        let last = state.last_used_idx;
        self.write16(layout.used_event(), last);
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
        last_used_idx != self.used_idx()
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
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        if state.avail_flags_shadow & VRING_AVAIL_F_NO_INTERRUPT != 0 {
            state.avail_flags_shadow &= !VRING_AVAIL_F_NO_INTERRUPT;
            if !self.0.event {
                self.write16(layout.avail_flags(), state.avail_flags_shadow);
            }
        }
        let outstanding = state.avail_idx_shadow.wrapping_sub(state.last_used_idx);
        let bufs = (u32::from(outstanding) * 3 / 4) as u16;
        self.write16(layout.used_event(), state.last_used_idx.wrapping_add(bufs));
        fence(Ordering::SeqCst);
        self.used_idx().wrapping_sub(state.last_used_idx) <= bufs
    }

    /// Take back a chain the device never used, after the device was
    /// reset (Linux's `virtqueue_detach_unused_buf`). `None` once there
    /// are none.
    pub fn detach_unused_buf(&self) -> Option<usize> {
        let layout = self.0.layout;
        let mut state = self.0.state.lock();
        let head = state.tokens.iter().position(Option::is_some)?;
        let token = state.tokens[head].take();
        self.detach_buf(&mut state, head as u16);
        state.avail_idx_shadow = state.avail_idx_shadow.wrapping_sub(1);
        self.write16(layout.avail_idx(), state.avail_idx_shadow);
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
        u32::from(self.0.layout.num)
    }

    /// How many descriptors are free.
    pub fn num_free(&self) -> u32 {
        u32::from(self.0.state.lock().num_free)
    }

    /// Where the device finds the descriptor table
    /// (`virtqueue_get_desc_addr`).
    pub fn desc_addr(&self) -> DmaAddress {
        self.0.ring.dma_address()
    }

    /// Where it finds the available ring (`virtqueue_get_avail_addr`).
    pub fn avail_addr(&self) -> DmaAddress {
        self.0.ring.dma_address() + self.0.layout.avail as u64
    }

    /// Where it finds the used ring (`virtqueue_get_used_addr`).
    pub fn used_addr(&self) -> DmaAddress {
        self.0.ring.dma_address() + self.0.layout.used as u64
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
