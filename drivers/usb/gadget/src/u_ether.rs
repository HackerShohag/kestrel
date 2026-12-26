// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2003-2005,2008 David Brownell
// Copyright (C) 2003-2004 Robert Schwebel, Benedikt Spranger
// Copyright (C) 2008 Nokia Corporation

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/function/u_ether.c, which is GPL-2.0+.

//! The network interface behind an Ethernet-over-USB function (`usb0`).
//!
//! An [`Ether`] is there from when it is made, host or not. When the host
//! turns the function on, the function gives it the two bulk endpoints and
//! a [`Framing`], which says how Ethernet frames become transfers
//! ([`Ether::connect`]); the interface has a carrier until
//! [`Ether::disconnect`].
//!
//! Where it differs from Linux's:
//!
//! - Frames are packed straight into a request's buffer. The first two
//!   transfers go at once; while two are on their way, frames gather in
//!   the next, which goes when it is full or one of the two is done. Linux
//!   takes a request per frame and has the function gather them, with a
//!   timer of 300 µs to send what is left. This way a lone frame does not
//!   wait, and under load transfers are as full.
//! - An interface that goes down leaves its transfers on their way alone,
//!   and queues no more to receive. Linux turns the endpoints off and on,
//!   which can cost the first packet after that, as it notes itself.
//! - While the host sleeps frames gather too, instead of being refused.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::error::{EBUSY, ECONNRESET, EINVAL, ESHUTDOWN, Result};
use kernel::net::{
    ETH_ALEN, ETH_DATA_LEN, ETH_HLEN, NetDevice, NetDeviceOps, NetdevTx, Registration,
    eth_random_addr, is_valid_ether_addr, register_netdev,
};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::usb::ch9::Speed;
use kernel::usb::gadget::{Complete, Ep, Gadget, Request};

/// The largest frame, so that a buffer with headers stays within 16 KiB.
pub const GETHER_MAX_ETH_FRAME_LEN: usize = 15412 + ETH_HLEN;
/// Requests each way at full speed.
const DEFAULT_QLEN: usize = 2;
/// How many times as many at high speed, unless told otherwise.
pub const QMULT_DEFAULT: usize = 5;
/// This many transfers are on their way before frames gather.
const TX_EAGER: usize = 2;

/// What the host wants to receive (`SET_ETHERNET_PACKET_FILTER`).
pub const PACKET_TYPE_PROMISCUOUS: u16 = 1 << 0;
pub const PACKET_TYPE_ALL_MULTICAST: u16 = 1 << 1;
pub const PACKET_TYPE_DIRECTED: u16 = 1 << 2;
pub const PACKET_TYPE_BROADCAST: u16 = 1 << 3;
/// Everything, until the host says otherwise.
pub const DEFAULT_FILTER: u16 = PACKET_TYPE_BROADCAST
    | PACKET_TYPE_ALL_MULTICAST
    | PACKET_TYPE_PROMISCUOUS
    | PACKET_TYPE_DIRECTED;

/// A transfer to the host that frames are being put into. What the fields
/// say is up to the [`Framing`].
#[derive(Clone, Debug, Default)]
pub struct Pack {
    /// How much of the buffer is taken.
    pub len: usize,
    /// How much of it may be.
    pub limit: usize,
    /// The format it was begun in.
    pub format: u32,
    /// Where the frames are.
    pub frames: Vec<Range<usize>>,
}

/// How a function moves Ethernet frames in transfers, and what it wants to
/// know: the callbacks of Linux's `struct gether`.
pub trait Framing: Send + Sync {
    /// The largest transfers there are, to the host and from it.
    fn sizes(&self) -> (usize, usize);
    /// The packet filter the host set.
    fn filter(&self) -> u16;
    /// Begin a transfer to the host in `buf`.
    fn begin(&self, buf: &mut [u8]) -> Pack;
    /// Put `frame` into it. False if there is no room.
    fn add(&self, pack: &mut Pack, buf: &mut [u8], frame: &[u8]) -> bool;
    /// Whether a frame of `len` bytes would go into it.
    fn has_room(&self, pack: &Pack, len: usize) -> bool;
    /// Make it complete, and say how long it is and whether an empty
    /// packet is to end it if its last packet is full.
    fn finish(&self, pack: Pack, buf: &mut [u8]) -> (usize, bool);
    /// Where the frames are in a transfer from the host. An error if
    /// anything about it is wrong.
    fn unwrap(&self, transfer: &[u8]) -> Result<Vec<Range<usize>>>;
    /// The interface went up or down here.
    fn open(&self);
    fn close(&self);
}

/// How the interface is to be, the settings Linux has in configfs.
#[derive(Clone, Debug)]
pub struct Options {
    /// The interface's address; one is made up if there is none.
    pub dev_addr: Option<[u8; ETH_ALEN]>,
    /// The address the host's end gets.
    pub host_addr: Option<[u8; ETH_ALEN]>,
    /// Requests at high speed, as a multiple of those at full speed.
    pub qmult: usize,
    /// Its name; `%d` in it becomes a number.
    pub ifname: String,
    pub mtu: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            dev_addr: None,
            host_addr: None,
            qmult: QMULT_DEFAULT,
            ifname: "usb%d".into(),
            mtu: ETH_DATA_LEN,
        }
    }
}

/// The function's side of a connection.
pub struct Gether {
    pub gadget: Arc<Gadget>,
    pub ep_in: Arc<Ep>,
    pub ep_out: Arc<Ep>,
    pub framing: Arc<dyn Framing>,
}

struct Transmit {
    /// Boxed as endpoints take and return them.
    #[allow(clippy::vec_box)]
    idle: Vec<Box<Request>>,
    /// The transfer that frames gather in.
    filling: Option<(Box<Request>, Pack)>,
    in_flight: usize,
    suspended: bool,
}

/// The time from the host turning the function on to it being off again.
struct Link {
    usb: Gether,
    /// Held while a transfer is queued, so that they stay in order.
    tx: Mutex<Transmit>,
    #[allow(clippy::vec_box)]
    rx_idle: SpinLock<Vec<Box<Request>>>,
}

impl Link {
    /// Send the transfer that frames gather in.
    fn flush(&self, tx: &mut Transmit) {
        let Some((mut request, pack)) = tx.filling.take() else {
            return;
        };
        let (length, zero) = self.usb.framing.finish(pack, request.buf_mut());
        request.length = length;
        request.zero = zero;
        match self.usb.ep_in.queue(request) {
            Ok(()) => tx.in_flight += 1,
            // Its frames are lost; the endpoint is going.
            Err(failed) => tx.idle.push(failed.request),
        }
    }

    /// Queue what is idle to receive (`rx_fill`).
    fn receive(&self) {
        loop {
            let Some(mut request) = self.rx_idle.lock().pop() else {
                return;
            };
            request.length = request.buf().len();
            if let Err(failed) = self.usb.ep_out.queue(request) {
                self.rx_idle.lock().push(failed.request);
                return;
            }
        }
    }
}

/// Linux's `struct eth_dev`.
struct EthDev {
    qmult: usize,
    netdev: SpinLock<Option<NetDevice>>,
    link: SpinLock<Option<Arc<Link>>>,
    /// Whether the interface is up. Held while that or the link changes.
    opened: Mutex<bool>,
    /// The same, for the paths that move data.
    running: AtomicBool,
    me: Weak<EthDev>,
}

impl EthDev {
    fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().clone()
    }

    fn netdev(&self) -> Option<NetDevice> {
        self.netdev.lock().clone()
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// What brings a link's requests back to `then`, unless the link is
    /// gone.
    fn completion(
        &self,
        link: &Weak<Link>,
        then: fn(&EthDev, &Arc<Link>, Box<Request>),
    ) -> Complete {
        let (dev, link) = (self.me.clone(), link.clone());
        Arc::new(move |_ep, request| {
            if let (Some(dev), Some(link)) = (dev.upgrade(), link.upgrade()) {
                then(&dev, &link, request);
            }
        })
    }

    fn make_link(&self, usb: Gether) -> Result<Arc<Link>> {
        let requests = match usb.gadget.speed() {
            Speed::High => self.qmult * DEFAULT_QLEN,
            _ => DEFAULT_QLEN,
        };
        let (in_size, out_size) = usb.framing.sizes();
        let link = Arc::new(Link {
            usb,
            tx: Mutex::__new(Transmit {
                idle: Vec::new(),
                filling: None,
                in_flight: 0,
                suspended: false,
            }),
            rx_idle: SpinLock::__new(Vec::new()),
        });
        let me = Arc::downgrade(&link);
        let sent = self.completion(&me, EthDev::tx_complete);
        let received = self.completion(&me, EthDev::rx_complete);
        for _ in 0..requests {
            let request = link.usb.ep_in.alloc_request(in_size, sent.clone())?;
            link.tx.lock().idle.push(request);
            let request = link.usb.ep_out.alloc_request(out_size, received.clone())?;
            link.rx_idle.lock().push(request);
        }
        Ok(link)
    }

    /// `eth_start`.
    fn start(&self, link: &Link) {
        link.receive();
        if let Some(netdev) = self.netdev() {
            netdev.wake_queue();
        }
    }

    /// Tell the function whether the interface is up, for the host.
    fn tell(link: &Link, opened: bool) {
        if opened {
            link.usb.framing.open();
        } else {
            link.usb.framing.close();
        }
    }

    fn tx_complete(&self, link: &Arc<Link>, request: Box<Request>) {
        let gone =
            matches!(request.status, Err(error) if error == ESHUTDOWN || error == ECONNRESET);
        let mut tx = link.tx.lock();
        tx.in_flight = tx.in_flight.saturating_sub(1);
        tx.idle.push(request);
        if gone {
            return;
        }
        if !tx.suspended {
            link.flush(&mut tx);
        }
        if let Some(netdev) = self.netdev()
            && netdev.carrier_ok()
        {
            netdev.wake_queue();
        }
    }

    fn rx_complete(&self, link: &Arc<Link>, request: Box<Request>) {
        if self.running()
            && request.status.is_ok()
            && let Some(netdev) = self.netdev()
        {
            let data = request.received();
            match link.usb.framing.unwrap(data) {
                Ok(frames) => {
                    for frame in frames {
                        if (ETH_HLEN..=GETHER_MAX_ETH_FRAME_LEN).contains(&frame.len()) {
                            netdev.receive(&data[frame]);
                        }
                    }
                }
                Err(_) => pr_debug!("{}: a bad transfer\n", netdev.name()),
            }
        }
        let gone =
            matches!(request.status, Err(error) if error == ESHUTDOWN || error == ECONNRESET);
        link.rx_idle.lock().push(request);
        // Looked at after the request is idle: if the interface comes up
        // now, one of the two sides sees it.
        if self.running() && !gone {
            link.receive();
        }
    }
}

impl NetDeviceOps for EthDev {
    /// `eth_mac_addr` leaves it to the stack.
    fn set_mac_address(&self, _addr: &[u8; ETH_ALEN]) -> Result {
        Ok(())
    }

    /// `eth_open`.
    fn open(&self) -> Result {
        let mut opened = self.opened.lock();
        *opened = true;
        self.running.store(true, Ordering::Release);
        if let Some(link) = self.link() {
            self.start(&link);
            Self::tell(&link, true);
        }
        Ok(())
    }

    /// `eth_stop`.
    fn stop(&self) {
        let mut opened = self.opened.lock();
        *opened = false;
        self.running.store(false, Ordering::Release);
        if let Some(link) = self.link() {
            Self::tell(&link, false);
        }
    }

    /// `eth_start_xmit`.
    fn start_xmit(&self, frame: &[u8]) -> NetdevTx {
        let Some(link) = self.link() else {
            return NetdevTx::Ok;
        };
        let framing = &link.usb.framing;
        let filter = framing.filter();
        if filter & PACKET_TYPE_PROMISCUOUS == 0
            && frame.first().is_some_and(|first| first & 1 != 0)
        {
            // As Linux, ignore a filter of single groups.
            let kind = match frame.starts_with(&[0xff; ETH_ALEN]) {
                true => PACKET_TYPE_BROADCAST,
                false => PACKET_TYPE_ALL_MULTICAST,
            };
            if filter & kind == 0 {
                return NetdevTx::Ok;
            }
        }
        let mut wake = false;
        let mut tx = link.tx.lock();
        let taken = loop {
            if tx.filling.is_none() {
                let Some(mut request) = tx.idle.pop() else {
                    break false;
                };
                let pack = framing.begin(request.buf_mut());
                tx.filling = Some((request, pack));
                wake = tx.suspended;
            }
            let Some((request, pack)) = &mut tx.filling else {
                break false;
            };
            if framing.add(pack, request.buf_mut(), frame) {
                break true;
            }
            if pack.frames.is_empty() {
                // It fits in no transfer.
                break true;
            }
            if tx.suspended {
                break false;
            }
            link.flush(&mut tx);
        };
        let full = tx
            .filling
            .as_ref()
            .is_some_and(|(_, pack)| !framing.has_room(pack, frame.len()));
        if !tx.suspended && (full || tx.in_flight < TX_EAGER) {
            link.flush(&mut tx);
        }
        // Something is on its way or gathering then, so that the queue is
        // woken again.
        let room = match &tx.filling {
            Some(_) if tx.suspended => !full,
            Some(_) => true,
            None => !tx.idle.is_empty(),
        };
        if !(taken && room)
            && let Some(netdev) = self.netdev()
        {
            netdev.stop_queue();
        }
        drop(tx);
        if wake {
            let _ = link.usb.gadget.wakeup();
        }
        if taken { NetdevTx::Ok } else { NetdevTx::Busy }
    }
}

/// A network interface for a USB function; dropping it takes the interface
/// away.
pub struct Ether {
    registration: Registration,
    dev: Arc<EthDev>,
    host_mac: [u8; ETH_ALEN],
}

impl Ether {
    /// Make the interface (`gether_setup_name` and
    /// `gether_register_netdev`).
    pub fn new(options: &Options) -> Result<Ether> {
        let address = |wanted: Option<[u8; ETH_ALEN]>| {
            wanted
                .filter(is_valid_ether_addr)
                .unwrap_or_else(eth_random_addr)
        };
        let max = GETHER_MAX_ETH_FRAME_LEN - ETH_HLEN;
        if options.qmult == 0 || !(1..=max).contains(&options.mtu) {
            return Err(EINVAL);
        }
        let mac = address(options.dev_addr);
        let dev = Arc::new_cyclic(|me| EthDev {
            qmult: options.qmult,
            netdev: SpinLock::__new(None),
            link: SpinLock::__new(None),
            opened: Mutex::__new(false),
            running: AtomicBool::new(false),
            me: me.clone(),
        });
        let registration = register_netdev(&options.ifname, mac, options.mtu, dev.clone())?;
        *dev.netdev.lock() = Some(registration.device().clone());
        let ether = Ether {
            registration,
            dev,
            host_mac: address(options.host_addr),
        };
        let text = |mac: [u8; ETH_ALEN]| mac.map(|byte| alloc::format!("{byte:02x}")).join(":");
        pr_info!(
            "{}: MAC {}, HOST MAC {}\n",
            ether.name(),
            text(mac),
            text(ether.host_mac)
        );
        Ok(ether)
    }

    /// The interface's name (`usb0`).
    pub fn name(&self) -> &str {
        self.registration.device().name()
    }

    /// The address of the host's end.
    pub fn host_mac(&self) -> [u8; ETH_ALEN] {
        self.host_mac
    }

    /// The host turned the function on (`gether_connect`).
    pub fn connect(&self, usb: Gether) -> Result {
        let dev = &self.dev;
        let opened = dev.opened.lock();
        if dev.link().is_some() {
            return Err(EBUSY);
        }
        let (ep_in, ep_out) = (usb.ep_in.clone(), usb.ep_out.clone());
        let link = ep_in
            .enable()
            .and_then(|()| ep_out.enable())
            .and_then(|()| dev.make_link(usb))
            .inspect_err(|_| {
                let _ = ep_out.disable();
                let _ = ep_in.disable();
            })?;
        *dev.link.lock() = Some(link.clone());
        EthDev::tell(&link, *opened);
        self.registration.device().carrier_on();
        if *opened {
            dev.start(&link);
        }
        Ok(())
    }

    /// The host is gone or turned the function off (`gether_disconnect`).
    pub fn disconnect(&self) {
        let dev = &self.dev;
        let _opened = dev.opened.lock();
        let Some(link) = dev.link.lock().take() else {
            return;
        };
        let netdev = self.registration.device();
        netdev.stop_queue();
        netdev.carrier_off();
        // All requests come back before these return, and go with the link.
        let _ = link.usb.ep_in.disable();
        let _ = link.usb.ep_out.disable();
    }

    /// The host sleeps (`gether_suspend`).
    pub fn suspend(&self) {
        let Some(link) = self.dev.link() else { return };
        let busy = link.tx.lock().in_flight > 0;
        // It is not to sleep with frames on their way.
        if busy && link.usb.gadget.wakeup().is_ok() {
            return;
        }
        link.tx.lock().suspended = true;
    }

    /// The host woke up (`gether_resume`).
    pub fn resume(&self) {
        let Some(link) = self.dev.link() else { return };
        let mut tx = link.tx.lock();
        if core::mem::take(&mut tx.suspended) {
            link.flush(&mut tx);
            self.registration.device().wake_queue();
        }
    }
}

impl Drop for Ether {
    fn drop(&mut self) {
        self.disconnect();
    }
}
