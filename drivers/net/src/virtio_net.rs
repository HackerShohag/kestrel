// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2007 Rusty Russell <rusty@rustcorp.com.au> IBM Corporation

// Translated in part from Linux 7.3.5's drivers/net/virtio_net.c
// (GPL-2.0-or-later, used here under GPL-2.0-only), onto kestrel-rfl.

//! A network driver using virtio.
//!
//! One queue pair: frames arrive in the receive queue, in buffers of the
//! device's DMA memory posted beforehand (Linux's "small" buffers: a
//! header and room for a full frame), and go out through the send queue,
//! a header and the frame in one buffer. Kestrel has no streaming DMA
//! mappings, so frames are copied into and out of those buffers, and a
//! receive buffer is posted again once its frame is copied out (Linux
//! takes a new one from its page pool). Receiving runs in NAPI's task:
//! the receive queue's interrupt callback turns its interrupts off and
//! schedules it. Sent buffers are taken back on the next send, and when
//! the queue had filled, its interrupt wakes it (Linux without
//! `napi_tx`).
//!
//! Left out: mergeable and big receive buffers (so no MTU above 1500 and
//! no `VIRTIO_NET_F_MTU`), checksum and segmentation offloads, the
//! control queue and everything that needs it (receive modes, VLAN
//! filters, MAC changes, announcements, more queue pairs, RSS), XDP,
//! interrupt coalescing, statistics from the device, ethtool and
//! failover.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};

use kernel::device::Core;
use kernel::dma::Coherent;
use kernel::error::code::EINVAL;
use kernel::net::{
    ETH_ALEN, ETH_DATA_LEN, ETH_HLEN, NAPI_POLL_WEIGHT, Napi, NapiScheduler, NetDevice,
    NetDeviceOps, NetdevTx, Registration, register_netdev,
};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;
use kernel::virtio::{self, Device, DeviceId, Driver, Sg, Virtqueue, VirtqueueInfo};

const VIRTIO_NET_F_MAC: u32 = 5;
const VIRTIO_NET_F_STATUS: u32 = 16;

const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Offsets in `struct virtio_net_config`.
mod config {
    pub const MAC: usize = 0;
    pub const STATUS: usize = 6;
}

/// `struct virtio_net_hdr_mrg_rxbuf`, the header every frame carries
/// with `VIRTIO_F_VERSION_1`: flags, GSO type, header length, GSO size,
/// checksum start and offset, number of buffers.
const HDR_LEN: usize = 12;
const VLAN_HLEN: usize = 4;
/// The largest frame a small buffer takes.
const GOOD_PACKET_LEN: usize = ETH_HLEN + VLAN_HLEN + ETH_DATA_LEN;
/// Free descriptors below which the send queue stops: a frame takes one
/// here (Linux's `MAX_SKB_FRAGS + 2`).
const TX_ROOM: u32 = 2;

/// Buffers a queue gave the device, by token.
struct Buffers {
    by_token: BTreeMap<usize, Coherent<[u8]>>,
    next: usize,
}

impl Buffers {
    fn new() -> Buffers {
        Buffers {
            by_token: BTreeMap::new(),
            next: 0,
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
}

struct SendQueue {
    vq: Virtqueue,
    /// Its lock is Linux's transmit queue lock.
    bufs: SpinLock<Buffers>,
}

/// Linux's `struct virtnet_info`, for the one queue pair.
struct VirtnetInfo {
    vdev: ARef<Device>,
    rq: ReceiveQueue,
    sq: SendQueue,
    /// The network device, once registered.
    dev: SpinLock<Option<NetDevice>>,
    /// The link status last seen (`VIRTIO_NET_S_LINK_UP`).
    status: AtomicU16,
}

impl VirtnetInfo {
    fn netdev(&self) -> Option<NetDevice> {
        self.dev.lock().clone()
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

/// Post a receive buffer (Linux's `add_recvbuf_small`): a header and a
/// full frame.
fn add_recvbuf_small(rq: &ReceiveQueue, bufs: &mut Buffers, buffer: Coherent<[u8]>) -> Result {
    let token = bufs.token();
    let sg = Sg::whole(&buffer)?;
    rq.vq.add_sgs(&[], &[sg], token)?;
    bufs.by_token.insert(token, buffer);
    Ok(())
}

/// Fill the receive queue with buffers, reusing `spare` ones first
/// (Linux's `try_fill_recv`); false if memory ran out. The device is
/// notified, after the queue's lock is let go.
fn try_fill_recv(info: &VirtnetInfo, spare: Vec<Coherent<[u8]>>) -> bool {
    let rq = &info.rq;
    let mut ok = true;
    let kick = {
        let mut bufs = rq.bufs.lock();
        let mut spare = spare.into_iter();
        while rq.vq.num_free() > 0 {
            let buffer = match spare.next() {
                Some(buffer) => buffer,
                None => match info
                    .vdev
                    .dma()
                    .zeroed_slice::<u8>(HDR_LEN + GOOD_PACKET_LEN)
                {
                    Ok(buffer) => buffer,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
            };
            if add_recvbuf_small(rq, &mut bufs, buffer).is_err() {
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

/// Take up to `budget` frames (Linux's `virtnet_receive`): the frames,
/// and how many buffers came back.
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
            if !(HDR_LEN + ETH_HLEN..=HDR_LEN + GOOD_PACKET_LEN).contains(&len) {
                pr_debug!("virtio_net: short packet {}\n", len);
            } else {
                let mut frame = alloc::vec![0; len - HDR_LEN];
                if buffer.read_bytes(HDR_LEN, &mut frame).is_ok() {
                    frames.push(frame);
                }
            }
            spare.push(buffer);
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
        bufs.by_token.remove(&token);
    }
}

impl NetDeviceOps for VirtnetInfo {
    fn start_xmit(&self, frame: &[u8]) -> NetdevTx {
        let sq = &self.sq;
        let kick = {
            let mut bufs = sq.bufs.lock();
            free_old_xmit(sq, &mut bufs);
            let Ok(buffer) = self.vdev.dma().zeroed_slice::<u8>(HDR_LEN + frame.len()) else {
                return NetdevTx::Ok;
            };
            // The header stays zero: no offloads, and no checksum to do.
            if buffer.write_bytes(HDR_LEN, frame).is_err() {
                return NetdevTx::Ok;
            }
            let token = bufs.token();
            let added = Sg::whole(&buffer).and_then(|sg| sq.vq.add_sgs(&[sg], &[], token));
            if let Err(err) = added {
                // This should not happen: the queue stops before it fills.
                pr_warn!("virtio_net: unexpected TXQ failure: {:?}\n", err);
                return NetdevTx::Ok;
            }
            bufs.by_token.insert(token, buffer);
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

/// Follow the link status (Linux's `virtnet_config_changed_work`).
fn virtnet_update_status(info: &VirtnetInfo) {
    let up = if info.vdev.has_feature(VIRTIO_NET_F_STATUS) {
        // Ignore unknown (future) status bits.
        info.vdev.cread16(config::STATUS) & VIRTIO_NET_S_LINK_UP
    } else {
        VIRTIO_NET_S_LINK_UP
    };
    if info.status.swap(up, Ordering::AcqRel) == up {
        return;
    }
    let Some(dev) = info.netdev() else {
        return;
    };
    if up != 0 {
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

impl Driver for VirtioNet {
    type IdInfo = ();
    type Data<'bound> = VirtnetData;
    const ID_TABLE: virtio::IdTable<()> = &ID_TABLE;
    const FEATURES: &'static [u32] = &[VIRTIO_NET_F_MAC, VIRTIO_NET_F_STATUS];

    fn probe<'bound>(
        vdev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<VirtnetData, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || virtnet_probe(vdev))
    }

    fn unbind(vdev: &Device<Core<'_>>, this: Pin<&VirtnetData>) {
        // unregister_netdev: the interface goes, then the NAPI task. The
        // bus resets the device next, and the buffers go with the data.
        DEVICES.lock().remove(&vdev.index());
        drop(this.registration.lock().take());
        drop(this.napi.lock().take());
        drop(this.info.dev.lock().take());
    }

    fn config_changed(vdev: &Device) {
        let info = DEVICES.lock().get(&vdev.index()).cloned();
        if let Some(info) = info {
            virtnet_update_status(&info);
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

    // virtnet_find_vqs: receive queue 0, send queue 1.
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
    let mut vqs = vdev
        .find_vqs(&[
            VirtqueueInfo {
                name: Some(c"input.0"),
                callback: Some(rx_callback),
            },
            VirtqueueInfo {
                name: Some(c"output.0"),
                callback: Some(tx_callback),
            },
        ])?
        .into_iter();
    let rx = vqs.next().flatten().ok_or(EINVAL)?;
    let tx = vqs.next().flatten().ok_or(EINVAL)?;
    let info = Arc::new(VirtnetInfo {
        vdev: ARef::from(&**vdev),
        rq: ReceiveQueue {
            vq: rx,
            bufs: SpinLock::__new(Buffers::new()),
        },
        sq: SendQueue {
            vq: tx,
            bufs: SpinLock::__new(Buffers::new()),
        },
        dev: SpinLock::__new(None),
        status: AtomicU16::new(0),
    });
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

    vdev.device_ready();
    // virtnet_open: fill the receive queue, then poll once in case the
    // device filled buffers before NAPI was on.
    if !try_fill_recv(&info, Vec::new()) {
        pr_warn!("virtio_net: not all receive buffers could be posted\n");
    }
    virtnet_update_status(&info);
    napi.schedule();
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
