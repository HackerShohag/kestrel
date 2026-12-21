// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2007 Rusty Russell <rusty@rustcorp.com.au> IBM Corporation

// Translated in part from Linux 7.3.5's drivers/net/virtio_net.c
// (GPL-2.0-or-later, used here under GPL-2.0-only), onto kestrel-rfl.

//! A network driver using virtio.
//!
//! One queue pair: frames arrive in the receive queue, in buffers of the
//! device's DMA memory posted beforehand, and go out through the send
//! queue, a header and the frame in one buffer. The receive buffers are
//! Linux's "small" ones (a header and room for a full frame), or with
//! `VIRTIO_NET_F_MRG_RXBUF` its mergeable ones: sized by the average
//! frame (`get_mergeable_buf_len`), and a frame may take several, the
//! header saying how many. Kestrel has no streaming DMA mappings, so
//! frames are copied into and out of those buffers, and a receive buffer
//! of the right size is posted again once its frame is copied out (Linux
//! takes a new one from its page pool, whose buffers can be longer: the
//! last in a page takes the rest of it). Receiving runs in NAPI's task:
//! the receive queue's interrupt callback turns its interrupts off and
//! schedules it. Sent buffers are taken back on the next send, and when
//! the queue had filled, its interrupt wakes it (Linux without
//! `napi_tx`).
//!
//! With `VIRTIO_NET_F_CTRL_VQ` there is a control queue, and commands go
//! through it one at a time, the driver spinning for the answer as Linux
//! does: the receive mode (promiscuous, all-multicast and the MAC
//! filter table, from a work item as Linux's `rx_mode_work`), VLAN
//! filters, a new MAC address, and the acknowledgement of an
//! announcement. The device asks for an announcement (after it moved)
//! through its status; configuration changes are handled in a work item,
//! which tells the stack to notify the neighbours, then acknowledges.
//! `VIRTIO_NET_F_CTRL_GUEST_OFFLOADS` is taken as Linux takes it; with no
//! receive offloads (Kestrel takes none) there is nothing to switch.
//!
//! Left out: big receive buffers and MTUs above 1500 (so no
//! `VIRTIO_NET_F_MTU`), checksum and segmentation offloads, more queue
//! pairs and RSS, XDP, interrupt coalescing, statistics from the device,
//! ethtool (and so `virtqueue_resize`) and failover.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};

use kernel::device::Core;
use kernel::dma::Coherent;
use kernel::error::code::EINVAL;
use kernel::net::{
    ETH_ALEN, ETH_DATA_LEN, ETH_HLEN, NAPI_POLL_WEIGHT, Napi, NapiScheduler, NetDevice,
    NetDeviceOps, NetdevTx, Registration, RxMode, register_netdev,
};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Mutex, SpinLock};
use kernel::virtio::{self, Device, DeviceId, Driver, Sg, Virtqueue, VirtqueueInfo};
use kernel::workqueue::Work;

const VIRTIO_NET_F_CTRL_GUEST_OFFLOADS: u32 = 2;
const VIRTIO_NET_F_MAC: u32 = 5;
const VIRTIO_NET_F_MRG_RXBUF: u32 = 15;
const VIRTIO_NET_F_STATUS: u32 = 16;
const VIRTIO_NET_F_CTRL_VQ: u32 = 17;
const VIRTIO_NET_F_CTRL_RX: u32 = 18;
const VIRTIO_NET_F_CTRL_VLAN: u32 = 19;
const VIRTIO_NET_F_GUEST_ANNOUNCE: u32 = 21;
const VIRTIO_NET_F_CTRL_MAC_ADDR: u32 = 23;

const VIRTIO_NET_S_LINK_UP: u16 = 1;
const VIRTIO_NET_S_ANNOUNCE: u16 = 2;

/// Control queue commands (`include/uapi/linux/virtio_net.h`): a class,
/// a command, and the status the device answers.
mod ctrl {
    pub const OK: u8 = 0;
    pub const RX: u8 = 0;
    pub const RX_PROMISC: u8 = 0;
    pub const RX_ALLMULTI: u8 = 1;
    pub const MAC: u8 = 1;
    pub const MAC_TABLE_SET: u8 = 0;
    pub const MAC_ADDR_SET: u8 = 1;
    pub const VLAN: u8 = 2;
    pub const VLAN_ADD: u8 = 0;
    pub const VLAN_DEL: u8 = 1;
    pub const ANNOUNCE: u8 = 3;
    pub const ANNOUNCE_ACK: u8 = 0;
}

/// Offsets in `struct virtio_net_config`.
mod config {
    pub const MAC: usize = 0;
    pub const STATUS: usize = 6;
}

/// `struct virtio_net_hdr_mrg_rxbuf`, the header every frame carries
/// with `VIRTIO_F_VERSION_1`: flags, GSO type, header length, GSO size,
/// checksum start and offset, number of buffers.
const HDR_LEN: usize = 12;
/// Where the number of buffers is in it.
const NUM_BUFFERS: usize = 10;
const VLAN_HLEN: usize = 4;
/// The largest frame a small buffer takes.
const GOOD_PACKET_LEN: usize = ETH_HLEN + VLAN_HLEN + ETH_DATA_LEN;
/// Free descriptors below which the send queue stops: a frame takes one
/// here (Linux's `MAX_SKB_FRAGS + 2`).
const TX_ROOM: u32 = 2;
/// Linux's `ETH_MAX_MTU`, the device's `max_mtu` without
/// `VIRTIO_NET_F_MTU`.
const ETH_MAX_MTU: usize = 65535;
const PAGE_SIZE: usize = 4096;
const L1_CACHE_BYTES: usize = 64;

/// Linux's `DECLARE_EWMA(pkt_len, 0, 64)`: the average length of the
/// frames received, each new one weighing 1/64.
#[derive(Default)]
struct EwmaPktLen(usize);

impl EwmaPktLen {
    fn add(&mut self, value: usize) {
        self.0 = if self.0 == 0 {
            value
        } else {
            ((self.0 << 6) - self.0 + value) >> 6
        };
    }

    fn read(&self) -> usize {
        self.0
    }
}

/// The size of a send or receive buffer: a page, which any frame of the
/// MTU and any receive buffer Linux posts fit in. The device is given
/// only as much of it as Linux's driver would give, so it sees the same
/// buffers; the rest is there so that the buffer can be used again
/// whatever the next length.
const TX_BUFFER: usize = PAGE_SIZE;
/// How many send buffers the device has finished with are kept for the
/// next frames.
const TX_KEEP: usize = 256;

/// Buffers a queue gave the device, by token, with how much of each it
/// was given (Linux's `truesize` for a receive buffer).
struct Buffers {
    by_token: BTreeMap<usize, (Coherent<[u8]>, usize)>,
    /// Send buffers the device is done with, still mapped: allocating,
    /// mapping, unmapping and flushing the IOMMU for every frame (every
    /// acknowledgement) costs more than sending it. Kestrel's alone:
    /// Linux maps the frame's own pages, which Kestrel's devices may not
    /// reach.
    free: Vec<Coherent<[u8]>>,
    next: usize,
    /// The receive queue's average frame (`mrg_avg_pkt_len`).
    avg: EwmaPktLen,
}

impl Buffers {
    fn new() -> Buffers {
        Buffers {
            by_token: BTreeMap::new(),
            free: Vec::new(),
            next: 0,
            avg: EwmaPktLen::default(),
        }
    }

    fn token(&mut self) -> usize {
        let token = self.next;
        self.next = self.next.wrapping_add(1);
        token
    }
}

struct ReceiveQueue {
    vq: Virtqueue,
    /// Its lock is NAPI's: one poll at a time.
    bufs: SpinLock<Buffers>,
    /// The least a mergeable buffer holds (`mergeable_min_buf_len`).
    min_buf_len: usize,
}

struct SendQueue {
    vq: Virtqueue,
    /// Its lock is Linux's transmit queue lock.
    bufs: SpinLock<Buffers>,
}

/// The control queue and its lock (`cvq_lock`): one command at a time.
struct ControlQueue {
    vq: Virtqueue,
    /// Commands the device never answered (a broken queue): their memory
    /// stays until the device is reset.
    lost: Mutex<Vec<Coherent<[u8]>>>,
}

/// Linux's `struct virtnet_info`, for the one queue pair.
struct VirtnetInfo {
    vdev: ARef<Device>,
    rq: ReceiveQueue,
    sq: SendQueue,
    cvq: Option<ControlQueue>,
    mergeable_rx_bufs: bool,
    /// The network device, once registered.
    dev: SpinLock<Option<NetDevice>>,
    /// The link status last seen (`VIRTIO_NET_S_LINK_UP`).
    status: AtomicU16,
    /// The receive mode the stack asked for last, for `rx_mode_work`
    /// (Linux reads it from the device there).
    rx_mode: SpinLock<Option<RxMode>>,
    config_work: Work,
    rx_mode_work: Work,
}

impl VirtnetInfo {
    fn netdev(&self) -> Option<NetDevice> {
        self.dev.lock().clone()
    }

    /// Send a command through the control queue and check its status
    /// (`virtnet_send_command`): the class, the command and what goes
    /// with it, in pieces. Commands the device has, as its features say,
    /// should never fail unless malformed.
    fn virtnet_send_command(&self, class: u8, cmd: u8, out: &[&[u8]]) -> bool {
        // Caller should know better.
        let Some(cvq) = &self.cvq else {
            pr_err!("virtio_net: a command without a control queue\n");
            return false;
        };
        let lost = cvq.lost.lock();
        // The header, what goes out, and the status, which starts as ~0.
        let len = 2 + out.iter().map(|piece| piece.len()).sum::<usize>() + 1;
        let Ok(buffer) = self.vdev.dma().zeroed_slice::<u8>(len) else {
            return false;
        };
        let mut sgs = Vec::new();
        let mut at = 0;
        let mut written = true;
        let header = [class, cmd];
        for piece in Iterator::chain(core::iter::once(&header[..]), out.iter().copied()) {
            if piece.is_empty() {
                continue;
            }
            written &= buffer.write_bytes(at, piece).is_ok();
            match Sg::new(&buffer, at, piece.len()) {
                Ok(sg) => sgs.push(sg),
                Err(_) => return false,
            }
            at += piece.len();
        }
        written &= buffer.write_bytes(at, &[!0]).is_ok();
        let Ok(status) = Sg::new(&buffer, at, 1) else {
            return false;
        };
        if !written {
            return false;
        }
        if let Err(err) = cvq.vq.add_sgs(&sgs, &[status], 0) {
            dev_warn!(
                self.vdev.as_ref(),
                "Failed to add sgs for command vq: {}\n.",
                err.to_errno()
            );
            return false;
        }
        let mut answered = false;
        if cvq.vq.kick() {
            // Spin for a response: the kick traps into the device, which
            // should answer at once.
            loop {
                if cvq.vq.get_buf().is_some() {
                    answered = true;
                    break;
                }
                if cvq.vq.is_broken() {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        let mut answer = [!0u8];
        let _ = buffer.read_bytes(at, &mut answer);
        if !answered {
            let mut lost = lost;
            lost.push(buffer);
        }
        answer[0] == ctrl::OK
    }
}

/// The driver's data for a device.
struct VirtnetData {
    info: Arc<VirtnetInfo>,
    napi: SpinLock<Option<Napi>>,
    registration: SpinLock<Option<Registration>>,
}

/// Bound devices by their virtio index, for configuration changes, which
/// come without the driver's data.
static DEVICES: SpinLock<BTreeMap<u32, Arc<VirtnetInfo>>> = SpinLock::__new(BTreeMap::new());

/// Post a receive buffer (Linux's `add_recvbuf_small` and
/// `add_recvbuf_mergeable`, the buffer made by the caller).
fn add_recvbuf(
    rq: &ReceiveQueue,
    bufs: &mut Buffers,
    buffer: Coherent<[u8]>,
    len: usize,
) -> Result {
    let token = bufs.token();
    let sg = Sg::new(&buffer, 0, len)?;
    rq.vq.add_sgs(&[], &[sg], token)?;
    bufs.by_token.insert(token, (buffer, len));
    Ok(())
}

/// How long the next mergeable buffer is (`get_mergeable_buf_len`, with
/// no room for XDP): the average frame and a header, at least
/// `min_buf_len`, at most a page, in whole cache lines.
fn get_mergeable_buf_len(rq: &ReceiveQueue, avg: &EwmaPktLen) -> usize {
    // clamp_t: the upper bound wins over a larger lower one (a short
    // queue's `min_buf_len`).
    let len = HDR_LEN + avg.read().max(rq.min_buf_len).min(PAGE_SIZE - HDR_LEN);
    len.next_multiple_of(L1_CACHE_BYTES)
}

/// How large a mergeable buffer must be so that a queue full of them
/// holds at least one whole frame (`mergeable_min_buf_len`).
fn mergeable_min_buf_len(vq: &Virtqueue) -> usize {
    let rq_size = vq.vring_size().max(1) as usize;
    let buf_len = HDR_LEN + ETH_HLEN + VLAN_HLEN + ETH_MAX_MTU;
    let min_buf_len = buf_len.div_ceil(rq_size);
    (min_buf_len.max(HDR_LEN) - HDR_LEN).max(GOOD_PACKET_LEN)
}

/// Fill the receive queue with buffers, reusing `spare` ones first
/// (Linux's `try_fill_recv`); false if memory ran out. A buffer the device
/// has had is used again, mapped, rather than freed: allocating, mapping,
/// unmapping and flushing the IOMMU for each frame costs more than
/// receiving it.
/// The device is notified, after the queue's lock is let go.
fn try_fill_recv(info: &VirtnetInfo, spare: Vec<Coherent<[u8]>>) -> bool {
    let rq = &info.rq;
    let mut ok = true;
    let kick = {
        let mut bufs = rq.bufs.lock();
        let mut spare = spare.into_iter();
        while rq.vq.num_free() > 0 {
            let len = if info.mergeable_rx_bufs {
                get_mergeable_buf_len(rq, &bufs.avg)
            } else {
                HDR_LEN + GOOD_PACKET_LEN
            };
            let buffer = match spare.find(|buffer| buffer.size() >= len) {
                Some(buffer) => buffer,
                None => match info.vdev.dma().zeroed_slice::<u8>(len.max(TX_BUFFER)) {
                    Ok(buffer) => buffer,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
            };
            if add_recvbuf(rq, &mut bufs, buffer, len).is_err() {
                break;
            }
        }
        rq.vq.kick_prepare()
    };
    if kick {
        rq.vq.notify();
    }
    ok
}

/// The bytes of a used buffer: `len` of them, from `from` on.
fn used_bytes(buffer: &Coherent<[u8]>, from: usize, len: usize) -> Option<Vec<u8>> {
    let mut bytes = alloc::vec![0; len.checked_sub(from)?];
    buffer.read_bytes(from, &mut bytes).ok()?;
    Some(bytes)
}

/// A frame in mergeable buffers (`receive_mergeable`), the first of them
/// `buffer`, of which the device used `len` bytes; `None` if it is
/// dropped. The buffers it took are put in `spare`.
fn receive_mergeable(
    rq: &ReceiveQueue,
    bufs: &mut Buffers,
    (buffer, truesize): (Coherent<[u8]>, usize),
    len: usize,
    spare: &mut Vec<Coherent<[u8]>>,
) -> Option<Vec<u8>> {
    let mut header = [0u8; 2];
    let _ = buffer.read_bytes(NUM_BUFFERS, &mut header);
    let num_buffers = u16::from_le_bytes(header);
    // As Linux's `int num_buf`: none counts down past zero, and takes
    // buffers until there are no more.
    let mut num_buf = i32::from(num_buffers);
    // check_mergeable_len: no more than the buffer holds.
    let mut frame = if len > truesize {
        pr_debug!(
            "virtio_net: rx error: len {} exceeds truesize {}\n",
            len,
            truesize
        );
        None
    } else {
        used_bytes(&buffer, HDR_LEN, len)
    };
    spare.push(buffer);
    loop {
        num_buf -= 1;
        if num_buf == 0 {
            break;
        }
        let Some((token, len)) = rq.vq.get_buf() else {
            pr_debug!(
                "virtio_net: rx error: {} buffers out of {} missing\n",
                num_buf,
                num_buffers
            );
            return None;
        };
        let Some((next, truesize)) = bufs.by_token.remove(&token) else {
            pr_err!("virtio_net: the device used unknown token {}\n", token);
            return None;
        };
        let len = len as usize;
        // A frame already dropped still gives back the rest of its
        // buffers (`mergeable_buf_free`).
        if let Some(bytes) = frame.as_mut() {
            if len > truesize {
                pr_debug!(
                    "virtio_net: rx error: len {} exceeds truesize {}\n",
                    len,
                    truesize
                );
                frame = None;
            } else {
                match used_bytes(&next, 0, len) {
                    Some(more) => bytes.extend_from_slice(&more),
                    None => frame = None,
                }
            }
        }
        spare.push(next);
    }
    let frame = frame?;
    bufs.avg.add(frame.len());
    Some(frame)
}

/// Take up to `budget` frames (Linux's `virtnet_receive`): the frames,
/// and how many came.
fn virtnet_receive(info: &VirtnetInfo, budget: usize) -> (Vec<Vec<u8>>, usize) {
    let rq = &info.rq;
    let mut frames = Vec::new();
    let mut spare = Vec::new();
    let mut packets = 0;
    {
        let mut bufs = rq.bufs.lock();
        while packets < budget {
            let Some((token, len)) = rq.vq.get_buf() else {
                break;
            };
            packets += 1;
            let Some(buffer) = bufs.by_token.remove(&token) else {
                pr_err!("virtio_net: the device used unknown token {}\n", token);
                continue;
            };
            let len = len as usize;
            // receive_buf: a frame shorter than the header and an
            // Ethernet header is dropped.
            if len < HDR_LEN + ETH_HLEN {
                pr_debug!("virtio_net: short packet {}\n", len);
                spare.push(buffer.0);
            } else if info.mergeable_rx_bufs {
                if let Some(frame) = receive_mergeable(rq, &mut bufs, buffer, len, &mut spare) {
                    frames.push(frame);
                }
            } else {
                // receive_small: no more than a small buffer holds.
                if len <= HDR_LEN + GOOD_PACKET_LEN
                    && let Some(frame) = used_bytes(&buffer.0, HDR_LEN, len)
                {
                    frames.push(frame);
                }
                spare.push(buffer.0);
            }
        }
    }
    let full = rq.vq.num_free() > (budget as u32).min(rq.vq.vring_size()) / 2;
    if (full || !spare.is_empty()) && !try_fill_recv(info, spare) {
        // Retry the refill in the next poll.
        packets = budget;
    }
    (frames, packets)
}

/// NAPI's poll function (Linux's `virtnet_poll`).
fn virtnet_poll(info: &VirtnetInfo, budget: usize) -> usize {
    info.rq.vq.disable_cb();
    let (frames, received) = virtnet_receive(info, budget);
    // To the stack outside the queue's lock: it may answer at once.
    if let Some(dev) = info.netdev() {
        for frame in &frames {
            dev.receive(frame);
        }
    }
    // Out of packets? Interrupts on again, unless more came meanwhile
    // (virtqueue_napi_complete).
    if received < budget && !info.rq.vq.enable_cb() {
        info.rq.vq.disable_cb();
        return budget;
    }
    received
}

/// Take back the buffers the device has sent (Linux's `free_old_xmit`).
fn free_old_xmit(sq: &SendQueue, bufs: &mut Buffers) {
    while let Some((token, _len)) = sq.vq.get_buf() {
        if let Some((buffer, _)) = bufs.by_token.remove(&token)
            && buffer.size() == TX_BUFFER
            && bufs.free.len() < TX_KEEP
        {
            bufs.free.push(buffer);
        }
    }
}

impl NetDeviceOps for VirtnetInfo {
    const LIVE_ADDR_CHANGE: bool = true;

    fn start_xmit(&self, frame: &[u8]) -> NetdevTx {
        let sq = &self.sq;
        let kick = {
            let mut bufs = sq.bufs.lock();
            free_old_xmit(sq, &mut bufs);
            let len = HDR_LEN + frame.len();
            let buffer = match bufs.free.pop() {
                Some(buffer) if len <= buffer.size() => buffer,
                _ => match self.vdev.dma().zeroed_slice::<u8>(len.max(TX_BUFFER)) {
                    Ok(buffer) => buffer,
                    Err(_) => return NetdevTx::Ok,
                },
            };
            // A zero header: no offloads, and no checksum to do. A kept
            // buffer has the last frame's.
            if buffer.write_bytes(0, &[0; HDR_LEN]).is_err()
                || buffer.write_bytes(HDR_LEN, frame).is_err()
            {
                return NetdevTx::Ok;
            }
            let token = bufs.token();
            let added = Sg::new(&buffer, 0, len).and_then(|sg| sq.vq.add_sgs(&[sg], &[], token));
            if let Err(err) = added {
                // This should not happen: the queue stops before it fills.
                pr_warn!("virtio_net: unexpected TXQ failure: {:?}\n", err);
                return NetdevTx::Ok;
            }
            bufs.by_token.insert(token, (buffer, len));
            // check_sq_full_and_disable: stop before the queue is full,
            // and have its interrupt say when there is room again.
            if sq.vq.num_free() < TX_ROOM
                && let Some(dev) = self.netdev()
            {
                dev.stop_queue();
                if !sq.vq.enable_cb_delayed() {
                    // More just got used; recheck.
                    free_old_xmit(sq, &mut bufs);
                    if sq.vq.num_free() >= TX_ROOM {
                        dev.wake_queue();
                        sq.vq.disable_cb();
                    }
                }
            }
            sq.vq.kick_prepare()
        };
        if kick {
            sq.vq.notify();
        }
        NetdevTx::Ok
    }

    /// `virtnet_set_rx_mode`: the commands sleep, so a work item sends
    /// them.
    fn set_rx_mode(&self, mode: &RxMode) {
        *self.rx_mode.lock() = Some(mode.clone());
        self.rx_mode_work.schedule();
    }

    /// `virtnet_set_mac_address`.
    fn set_mac_address(&self, addr: &[u8; ETH_ALEN]) -> Result {
        if self.vdev.has_feature(VIRTIO_NET_F_CTRL_MAC_ADDR)
            && !self.virtnet_send_command(ctrl::MAC, ctrl::MAC_ADDR_SET, &[addr])
        {
            dev_warn!(
                self.vdev.as_ref(),
                "Failed to set mac address by vq command.\n"
            );
            return Err(EINVAL);
        }
        // Without the command, a modern device keeps its address: the
        // configuration's is read-only (Linux writes it only for legacy
        // devices).
        Ok(())
    }

    /// `virtnet_vlan_rx_add_vid`.
    fn vlan_rx_add_vid(&self, _proto: u16, vid: u16) -> Result {
        if !self.virtnet_send_command(ctrl::VLAN, ctrl::VLAN_ADD, &[&vid.to_le_bytes()]) {
            dev_warn!(self.vdev.as_ref(), "Failed to add VLAN ID {}.\n", vid);
        }
        Ok(())
    }

    /// `virtnet_vlan_rx_kill_vid`.
    fn vlan_rx_kill_vid(&self, _proto: u16, vid: u16) -> Result {
        if !self.virtnet_send_command(ctrl::VLAN, ctrl::VLAN_DEL, &[&vid.to_le_bytes()]) {
            dev_warn!(self.vdev.as_ref(), "Failed to kill VLAN ID {}.\n", vid);
        }
        Ok(())
    }
}

/// Send the receive mode the stack asked for (`virtnet_rx_mode_work`):
/// promiscuous or not, all-multicast or not, and the MAC filter table,
/// its unicast addresses then its multicast ones.
fn virtnet_rx_mode_work(info: &VirtnetInfo) {
    // We can't dynamically set ndo_set_rx_mode, so return gracefully.
    if !info.vdev.has_feature(VIRTIO_NET_F_CTRL_RX) {
        return;
    }
    let Some(mode) = info.rx_mode.lock().clone() else {
        return;
    };
    let dev = info.vdev.as_ref();
    let promisc = u8::from(mode.promisc);
    if !info.virtnet_send_command(ctrl::RX, ctrl::RX_PROMISC, &[&[promisc]]) {
        dev_warn!(
            dev,
            "Failed to {}able promisc mode.\n",
            if promisc != 0 { "en" } else { "dis" }
        );
    }
    let allmulti = u8::from(mode.allmulti);
    if !info.virtnet_send_command(ctrl::RX, ctrl::RX_ALLMULTI, &[&[allmulti]]) {
        dev_warn!(
            dev,
            "Failed to {}able allmulti mode.\n",
            if allmulti != 0 { "en" } else { "dis" }
        );
    }
    // struct virtio_net_ctrl_mac: a count, then the addresses.
    let table = |macs: &[[u8; ETH_ALEN]]| {
        let mut bytes = (macs.len() as u32).to_le_bytes().to_vec();
        for mac in macs {
            bytes.extend_from_slice(mac);
        }
        bytes
    };
    let (unicast, multicast) = (table(&mode.unicast), table(&mode.multicast));
    if !info.virtnet_send_command(ctrl::MAC, ctrl::MAC_TABLE_SET, &[&unicast, &multicast]) {
        dev_warn!(dev, "Failed to set MAC filter table.\n");
    }
}

/// The receive queue's callback (Linux's `skb_recv_done`).
fn skb_recv_done(napi: &SpinLock<Option<NapiScheduler>>, vq: &Virtqueue) {
    vq.disable_cb();
    let scheduler = napi.lock().clone();
    if let Some(scheduler) = scheduler {
        scheduler.schedule();
    }
}

/// The send queue's callback (Linux's `skb_xmit_done`, without
/// `napi_tx`): suppress further interrupts and let the stack send again.
fn skb_xmit_done(info: &SpinLock<Option<Weak<VirtnetInfo>>>, vq: &Virtqueue) {
    vq.disable_cb();
    let info = info.lock().as_ref().and_then(Weak::upgrade);
    if let Some(dev) = info.and_then(|info| info.netdev()) {
        dev.wake_queue();
    }
}

/// The device changed its configuration (`virtnet_config_changed_work`):
/// an announcement it asks for is made and acknowledged, and the link
/// status is followed.
fn virtnet_config_changed_work(info: &VirtnetInfo) {
    if !info.vdev.has_feature(VIRTIO_NET_F_STATUS) {
        return;
    }
    let mut v = info.vdev.cread16(config::STATUS);
    if v & VIRTIO_NET_S_ANNOUNCE != 0 {
        if let Some(dev) = info.netdev() {
            dev.notify_peers();
        }
        // virtnet_ack_link_announce.
        if !info.virtnet_send_command(ctrl::ANNOUNCE, ctrl::ANNOUNCE_ACK, &[]) {
            dev_warn!(info.vdev.as_ref(), "Failed to ack link announce.\n");
        }
    }
    // Ignore unknown (future) status bits.
    v &= VIRTIO_NET_S_LINK_UP;
    if info.status.swap(v, Ordering::AcqRel) == v {
        return;
    }
    let Some(dev) = info.netdev() else {
        return;
    };
    if v & VIRTIO_NET_S_LINK_UP != 0 {
        dev.carrier_on();
        dev.wake_queue();
    } else {
        dev.carrier_off();
        dev.stop_queue();
    }
}

/// A hardware address for a device that offers none (Linux's
/// `eth_hw_addr_random`): locally administered, unicast, made from the
/// clock and the device's index, as Kestrel has no random numbers for
/// drivers yet.
fn eth_hw_addr_random(index: u32) -> [u8; ETH_ALEN] {
    let now = kernel::time::Instant::<kernel::time::Monotonic>::now();
    let seed = (now.elapsed().as_nanos() as u64) ^ (u64::from(index) << 32);
    let bytes = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes();
    [
        (bytes[0] & 0xfe) | 0x02,
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
    ]
}

kernel::virtio_device_table!(
    ID_TABLE,
    <VirtioNet as Driver>::IdInfo,
    [(DeviceId::new(virtio::id::NET), ())]
);

/// The driver.
struct VirtioNet;

/// The features that need the control queue (`virtnet_validate_features`
/// fails without it), with their names.
const NEED_CTRL_VQ: [(u32, &str); 4] = [
    (VIRTIO_NET_F_CTRL_RX, "VIRTIO_NET_F_CTRL_RX"),
    (VIRTIO_NET_F_CTRL_VLAN, "VIRTIO_NET_F_CTRL_VLAN"),
    (VIRTIO_NET_F_GUEST_ANNOUNCE, "VIRTIO_NET_F_GUEST_ANNOUNCE"),
    (VIRTIO_NET_F_CTRL_MAC_ADDR, "VIRTIO_NET_F_CTRL_MAC_ADDR"),
];

impl Driver for VirtioNet {
    type IdInfo = ();
    type Data<'bound> = VirtnetData;
    const ID_TABLE: virtio::IdTable<()> = &ID_TABLE;
    const FEATURES: &'static [u32] = &[
        VIRTIO_NET_F_MAC,
        VIRTIO_NET_F_MRG_RXBUF,
        VIRTIO_NET_F_STATUS,
        VIRTIO_NET_F_CTRL_VQ,
        VIRTIO_NET_F_CTRL_RX,
        VIRTIO_NET_F_CTRL_VLAN,
        VIRTIO_NET_F_GUEST_ANNOUNCE,
        VIRTIO_NET_F_CTRL_MAC_ADDR,
        VIRTIO_NET_F_CTRL_GUEST_OFFLOADS,
    ];

    /// `virtnet_validate`, as far as it concerns the features taken.
    fn validate(vdev: &Device<Core<'_>>) -> Result {
        if !vdev.has_feature(VIRTIO_NET_F_CTRL_VQ) {
            for (fbit, name) in NEED_CTRL_VQ {
                if vdev.has_feature(fbit) {
                    // VIRTNET_FAIL_ON.
                    dev_err!(
                        vdev.as_ref(),
                        "device advertises feature {} but not VIRTIO_NET_F_CTRL_VQ",
                        name
                    );
                    return Err(EINVAL);
                }
            }
        }
        Ok(())
    }

    fn probe<'bound>(
        vdev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<VirtnetData, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || virtnet_probe(vdev))
    }

    fn unbind(vdev: &Device<Core<'_>>, this: Pin<&VirtnetData>) {
        // virtnet_remove: the work items stop, the interface goes, then
        // the NAPI task. The bus resets the device next, and the buffers
        // go with the data.
        DEVICES.lock().remove(&vdev.index());
        this.info.config_work.disable_sync();
        this.info.rx_mode_work.disable_sync();
        drop(this.registration.lock().take());
        drop(this.napi.lock().take());
        drop(this.info.dev.lock().take());
    }

    /// `virtnet_config_changed`: in a work item, as the announcement's
    /// acknowledgement waits for the device.
    fn config_changed(vdev: &Device) {
        let info = DEVICES.lock().get(&vdev.index()).cloned();
        if let Some(info) = info {
            info.config_work.schedule();
        }
    }
}

/// A MAC address as Linux's `%pM` prints it: `52:54:00:12:34:56`.
struct Mac<'a>(&'a [u8; ETH_ALEN]);

impl kernel::fmt::Display for Mac<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

fn virtnet_probe(vdev: &Device<Core<'_>>) -> Result<VirtnetData> {
    // Configuration may specify what MAC to use. Otherwise random.
    let mac = if vdev.has_feature(VIRTIO_NET_F_MAC) {
        let mut addr = [0u8; ETH_ALEN];
        vdev.cread_bytes(config::MAC, &mut addr);
        addr
    } else {
        let addr = eth_hw_addr_random(vdev.index());
        dev_info!(
            vdev.as_ref(),
            "Assigned random MAC address {}\n",
            Mac(&addr)
        );
        addr
    };
    let mergeable_rx_bufs = vdev.has_feature(VIRTIO_NET_F_MRG_RXBUF);
    let has_cvq = vdev.has_feature(VIRTIO_NET_F_CTRL_VQ);

    // virtnet_find_vqs: receive queue 0, send queue 1, then the control
    // queue, which interrupts for nothing.
    let napi_slot = Arc::new(SpinLock::__new(None::<NapiScheduler>));
    let info_slot = Arc::new(SpinLock::__new(None::<Weak<VirtnetInfo>>));
    let rx_callback: virtio::Callback = {
        let napi_slot = napi_slot.clone();
        Arc::new(move |vq: &Virtqueue| skb_recv_done(&napi_slot, vq))
    };
    let tx_callback: virtio::Callback = {
        let info_slot = info_slot.clone();
        Arc::new(move |vq: &Virtqueue| skb_xmit_done(&info_slot, vq))
    };
    let mut queues = alloc::vec![
        VirtqueueInfo {
            name: Some(c"input.0"),
            callback: Some(rx_callback),
        },
        VirtqueueInfo {
            name: Some(c"output.0"),
            callback: Some(tx_callback),
        },
    ];
    if has_cvq {
        queues.push(VirtqueueInfo {
            name: Some(c"control"),
            callback: None,
        });
    }
    let mut vqs = vdev.find_vqs(&queues)?.into_iter();
    let rx = vqs.next().flatten().ok_or(EINVAL)?;
    let tx = vqs.next().flatten().ok_or(EINVAL)?;
    let cvq = if has_cvq {
        Some(vqs.next().flatten().ok_or(EINVAL)?)
    } else {
        None
    };
    let min_buf_len = mergeable_min_buf_len(&rx);
    let info = Arc::new_cyclic(|weak: &Weak<VirtnetInfo>| {
        let (config, rx_mode) = (weak.clone(), weak.clone());
        VirtnetInfo {
            vdev: ARef::from(&**vdev),
            rq: ReceiveQueue {
                vq: rx,
                bufs: SpinLock::__new(Buffers::new()),
                min_buf_len,
            },
            sq: SendQueue {
                vq: tx,
                bufs: SpinLock::__new(Buffers::new()),
            },
            cvq: cvq.map(|vq| ControlQueue {
                vq,
                lost: Mutex::__new(Vec::new()),
            }),
            mergeable_rx_bufs,
            dev: SpinLock::__new(None),
            status: AtomicU16::new(0),
            rx_mode: SpinLock::__new(None),
            config_work: Work::new(move || {
                if let Some(info) = config.upgrade() {
                    virtnet_config_changed_work(&info);
                }
            }),
            rx_mode_work: Work::new(move || {
                if let Some(info) = rx_mode.upgrade() {
                    virtnet_rx_mode_work(&info);
                }
            }),
        }
    });
    // Until the device is ready.
    info.rx_mode_work.disable();
    *info_slot.lock() = Some(Arc::downgrade(&info));

    let polled = info.clone();
    let napi = Napi::new(
        "virtio_net",
        NAPI_POLL_WEIGHT,
        alloc::boxed::Box::new(move |budget| virtnet_poll(&polled, budget)),
    )?;
    *napi_slot.lock() = Some(napi.scheduler());

    let registration = register_netdev("eth%d", mac, ETH_DATA_LEN, info.clone())?;
    dev_info!(
        vdev.as_ref(),
        "{}: {}\n",
        registration.device().name(),
        Mac(&mac)
    );
    *info.dev.lock() = Some(registration.device().clone());
    DEVICES.lock().insert(vdev.index(), info.clone());

    // No configuration changes until the device is open.
    vdev.config_driver_disable();
    vdev.device_ready();
    // A random MAC address has been assigned: tell the device. Many work
    // without it, so its absence does not fail the probe.
    if !vdev.has_feature(VIRTIO_NET_F_MAC)
        && vdev.has_feature(VIRTIO_NET_F_CTRL_MAC_ADDR)
        && !info.virtnet_send_command(ctrl::MAC, ctrl::MAC_ADDR_SET, &[&mac])
    {
        pr_debug!("virtio_net: setting MAC address failed\n");
        DEVICES.lock().remove(&vdev.index());
        drop(registration);
        return Err(EINVAL);
    }
    // virtnet_open: fill the receive queue, then poll once in case the
    // device filled buffers before NAPI was on.
    if !try_fill_recv(&info, Vec::new()) {
        pr_warn!("virtio_net: not all receive buffers could be posted\n");
    }
    // The link status comes from the configuration if the device reports
    // it, as a change does once the device is open and the bus lets
    // changes through after probing (`virtio_config_changed`, then
    // `virtnet_open`'s `virtio_config_driver_enable`); otherwise the link
    // is taken to be up.
    if vdev.has_feature(VIRTIO_NET_F_STATUS) {
        vdev.config_changed();
        vdev.config_driver_enable();
    } else {
        info.status.store(VIRTIO_NET_S_LINK_UP, Ordering::Release);
        registration.device().carrier_on();
    }
    napi.schedule();
    // enable_rx_mode_work: a mode the stack gave meanwhile goes now.
    if info.rx_mode_work.enable() && info.rx_mode.lock().is_some() {
        info.rx_mode_work.schedule();
    }
    Ok(VirtnetData {
        info,
        napi: SpinLock::__new(Some(napi)),
        registration: SpinLock::__new(Some(registration)),
    })
}

kernel::module_virtio_driver! {
    type: VirtioNet,
    name: "virtio_net",
    authors: ["Rusty Russell"],
    description: "Virtio network driver",
    license: "GPL",
}
