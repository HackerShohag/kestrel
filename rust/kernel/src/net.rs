// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Networking: network devices and NAPI.
//!
//! Linux's Rust crate has no network device API yet (only PHYs, which
//! come with Linux's own `kernel::net::phy`); this one is Kestrel's,
//! shaped like Linux's C API so that drivers translate directly: a driver
//! implements [`NetDeviceOps`] (Linux's `ndo_start_xmit`), registers it
//! with [`register_netdev`] under a name template (`eth%d`), hands frames
//! it receives to [`NetDevice::receive`] (`netif_receive_skb`), and says
//! when the link comes and goes ([`NetDevice::carrier_on`],
//! `netif_carrier_on`) and when its transmit queue is full
//! ([`NetDevice::stop_queue`], `netif_stop_queue`). The device joins
//! `kestrel-net`'s stack through its registry, so a driver knows nothing
//! of namespaces.
//!
//! The stack says what else the device is to receive (Linux's
//! `ndo_set_rx_mode`, with the device's flags and multicast list as an
//! [`RxMode`]), asks it to take a new hardware address
//! (`ndo_set_mac_address`; the checks of `eth_prepare_mac_addr_change`
//! are made here first), and a driver whose device moved has the stack
//! tell the neighbours ([`NetDevice::notify_peers`]). The VLAN filter
//! operations (`ndo_vlan_rx_add_vid`) are there for drivers that have
//! them; Kestrel has no VLANs yet, so nothing calls them.
//!
//! Frames are whole Ethernet frames without their check sequence, as in
//! an `sk_buff` from `eth_type_trans`'s point of view. Kestrel has no
//! offloads yet: no checksums or segmentation by the card.
//!
//! [`Napi`] is Linux's NAPI: the driver's interrupt callback calls
//! [`Napi::schedule`] (with the device's interrupts for the queue off),
//! and a kernel task of the device's runs its poll function, which takes
//! up to its weight of frames and says how many it took; fewer than the
//! weight means it is done (`napi_complete_done`) and has turned the
//! interrupts on again.

pub mod phy;

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::boxed::Box as HeapBox;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use crate::error::{EADDRNOTAVAIL, EBUSY, EEXIST, EOPNOTSUPP, Error, Result};
use crate::sync::SpinLock;

pub use kestrel_net::RxMode;

/// Octets in an Ethernet address.
pub const ETH_ALEN: usize = 6;
/// Octets in an Ethernet header.
pub const ETH_HLEN: usize = 14;
/// The payload of a standard frame.
pub const ETH_DATA_LEN: usize = 1500;
/// A standard frame, without its check sequence.
pub const ETH_FRAME_LEN: usize = 1514;
/// Linux's `NAPI_POLL_WEIGHT`.
pub const NAPI_POLL_WEIGHT: usize = 64;

/// What `start_xmit` did with a frame (Linux's `netdev_tx_t`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetdevTx {
    /// Taken (sent, or dropped by the driver).
    Ok,
    /// Not taken: the queue is full. The frame is dropped here, as Kestrel
    /// has no queue in front of the driver; TCP sends it again.
    Busy,
}

/// A network device's operations (Linux's `struct net_device_ops`).
pub trait NetDeviceOps: Send + Sync + 'static {
    /// Send `frame` (`ndo_start_xmit`). Called from any task, perhaps
    /// several at once, never with the device's queue stopped.
    fn start_xmit(&self, frame: &[u8]) -> NetdevTx;

    /// The device may take a new address while up (Linux's
    /// `IFF_LIVE_ADDR_CHANGE`).
    const LIVE_ADDR_CHANGE: bool = false;

    /// What the device is to receive changed (`ndo_set_rx_mode`). Called
    /// while it is up, on the task that changed it, with no lock of the
    /// stack held. Linux calls it where drivers may not sleep, so a
    /// driver that must sleep schedules [`crate::workqueue::Work`].
    fn set_rx_mode(&self, _mode: &RxMode) {}

    /// Take `addr` as the hardware address (`ndo_set_mac_address`, after
    /// `eth_prepare_mac_addr_change`): once this returns `Ok`, the device
    /// has it (`eth_commit_mac_addr_change`). Without it, `EOPNOTSUPP`.
    fn set_mac_address(&self, _addr: &[u8; ETH_ALEN]) -> Result {
        Err(EOPNOTSUPP)
    }

    /// Receive VLAN `vid` of protocol `proto` (`ndo_vlan_rx_add_vid`).
    fn vlan_rx_add_vid(&self, _proto: u16, _vid: u16) -> Result {
        Ok(())
    }

    /// Stop receiving VLAN `vid` (`ndo_vlan_rx_kill_vid`).
    fn vlan_rx_kill_vid(&self, _proto: u16, _vid: u16) -> Result {
        Ok(())
    }
}

/// Linux's `is_valid_ether_addr`: neither multicast nor all zeros.
pub fn is_valid_ether_addr(addr: &[u8; ETH_ALEN]) -> bool {
    addr[0] & 1 == 0 && *addr != [0; ETH_ALEN]
}

fn errno(error: Error) -> kestrel_vfs::Errno {
    kestrel_vfs::Errno(u16::try_from(-error.to_errno()).unwrap_or(5))
}

/// What a device's link and the stack share.
struct State {
    carrier: AtomicBool,
    stopped: AtomicBool,
}

/// The [`kestrel_net::Link`] a registered device is to the stack.
struct Adapter<T: NetDeviceOps> {
    ops: Arc<T>,
    mac: SpinLock<[u8; ETH_ALEN]>,
    mtu: usize,
    state: Arc<State>,
}

impl<T: NetDeviceOps> kestrel_net::Link for Adapter<T> {
    fn transmit(&self, frame: Vec<u8>) {
        if self.state.stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.ops.start_xmit(&frame);
    }

    fn mac(&self) -> [u8; ETH_ALEN] {
        *self.mac.lock()
    }

    fn mtu(&self) -> usize {
        self.mtu
    }

    fn carrier(&self) -> bool {
        self.state.carrier.load(Ordering::Acquire)
    }

    fn set_rx_mode(&self, mode: &RxMode) {
        self.ops.set_rx_mode(mode);
    }

    fn set_mac(&self, mac: [u8; ETH_ALEN], up: bool) -> kestrel_vfs::Result<()> {
        // eth_prepare_mac_addr_change.
        if !T::LIVE_ADDR_CHANGE && up {
            return Err(errno(EBUSY));
        }
        if !is_valid_ether_addr(&mac) {
            return Err(errno(EADDRNOTAVAIL));
        }
        self.ops.set_mac_address(&mac).map_err(errno)?;
        *self.mac.lock() = mac;
        Ok(())
    }
}

struct Inner {
    name: String,
    state: Arc<State>,
    receiver: kestrel_net::device::Receiver,
    registration: SpinLock<Option<kestrel_net::device::Registration>>,
}

/// A registered network device (what a driver's `struct net_device *`
/// is): cheap to clone, and harmless once the device is gone.
#[derive(Clone)]
pub struct NetDevice {
    inner: Arc<Inner>,
}

impl NetDevice {
    /// Its name (`eth0`).
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// A frame arrived (`netif_receive_skb`). Call it from a task (NAPI's)
    /// with none of the driver's transmit locks held: the stack may answer
    /// through `start_xmit` before this returns.
    pub fn receive(&self, frame: &[u8]) {
        self.inner.receiver.receive(frame);
    }

    /// The link is up (`netif_carrier_on`).
    pub fn carrier_on(&self) {
        self.inner.state.carrier.store(true, Ordering::Release);
    }

    /// The link is down (`netif_carrier_off`): nothing is sent.
    pub fn carrier_off(&self) {
        self.inner.state.carrier.store(false, Ordering::Release);
    }

    /// Whether the link is up (`netif_carrier_ok`).
    pub fn carrier_ok(&self) -> bool {
        self.inner.state.carrier.load(Ordering::Acquire)
    }

    /// The transmit queue is full (`netif_stop_queue`): frames are
    /// dropped until [`NetDevice::wake_queue`].
    pub fn stop_queue(&self) {
        self.inner.state.stopped.store(true, Ordering::Release);
    }

    /// There is room again (`netif_wake_queue`).
    pub fn wake_queue(&self) {
        self.inner.state.stopped.store(false, Ordering::Release);
    }

    /// Whether the queue is stopped (`netif_queue_stopped`).
    pub fn queue_stopped(&self) -> bool {
        self.inner.state.stopped.load(Ordering::Acquire)
    }

    /// The device moved (to another host, after a migration): the stack
    /// tells the neighbours where it is (`netdev_notify_peers`).
    pub fn notify_peers(&self) {
        self.inner.receiver.notify_peers();
    }
}

/// A device's registration: dropping it unregisters the device
/// (`unregister_netdev`).
pub struct Registration {
    device: NetDevice,
}

impl Registration {
    /// The device.
    pub fn device(&self) -> &NetDevice {
        &self.device
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let registration = self.device.inner.registration.lock().take();
        drop(registration);
    }
}

/// Register a device with `ops`, its hardware address `mac` and MTU
/// `mtu`, named after `template` (`eth%d`). Its carrier starts off, as
/// Linux's does until the driver says otherwise.
///
/// `ops` must not hold the [`Registration`]: the stack holds `ops`.
pub fn register_netdev<T: NetDeviceOps>(
    template: &str,
    mac: [u8; ETH_ALEN],
    mtu: usize,
    ops: Arc<T>,
) -> Result<Registration> {
    let state = Arc::new(State {
        carrier: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
    });
    let link = Arc::new(Adapter {
        ops,
        mac: SpinLock::__new(mac),
        mtu,
        state: state.clone(),
    });
    let registration = kestrel_net::device::register(template, link).ok_or(EEXIST)?;
    let name = String::from(registration.name());
    Ok(Registration {
        device: NetDevice {
            inner: Arc::new(Inner {
                name,
                state,
                receiver: registration.receiver(),
                registration: SpinLock::__new(Some(registration)),
            }),
        },
    })
}

/// The poll function of a [`Napi`]: takes up to `budget` frames and
/// returns how many it took.
pub type Poll = HeapBox<dyn Fn(usize) -> usize + Send + Sync>;

/// Wake-ups of a [`Napi`]'s task, shared with it.
struct Wake {
    scheduled: AtomicBool,
    /// Set while the host's stand-in runs the poll function.
    #[cfg(not(target_os = "none"))]
    running: AtomicBool,
    #[cfg(target_os = "none")]
    queue: crate::sync::WaitQueue,
}

struct NapiInner {
    weight: usize,
    poll: Poll,
}

/// A NAPI context (Linux's `struct napi_struct`): see the module's
/// documentation. Dropping it ends its task (`netif_napi_del`).
pub struct Napi {
    /// Its task polls through a weak reference, so that dropping the
    /// context ends the task.
    inner: Arc<NapiInner>,
    wake: Arc<Wake>,
}

impl Napi {
    /// A context that runs `poll` with `weight` as its budget
    /// (`netif_napi_add_weight`), on a kernel task called `name`.
    pub fn new(name: &'static str, weight: usize, poll: Poll) -> Result<Napi> {
        let inner = Arc::new(NapiInner {
            weight: weight.max(1),
            poll,
        });
        let wake = Arc::new(Wake {
            scheduled: AtomicBool::new(false),
            #[cfg(not(target_os = "none"))]
            running: AtomicBool::new(false),
            #[cfg(target_os = "none")]
            queue: crate::sync::WaitQueue::new(),
        });
        #[cfg(target_os = "none")]
        {
            let weak = Arc::downgrade(&inner);
            let shared = wake.clone();
            kestrel_sched::spawn(name, move || run(&weak, &shared)).ok_or(crate::error::ENOMEM)?;
        }
        #[cfg(not(target_os = "none"))]
        let _ = name;
        Ok(Napi { inner, wake })
    }

    /// Have the poll function run (`napi_schedule`). Callable from an
    /// interrupt callback.
    pub fn schedule(&self) {
        schedule(&self.inner, &self.wake);
    }

    /// A handle that schedules this context while it exists, for
    /// callbacks made before it (a queue's interrupt callback).
    pub fn scheduler(&self) -> NapiScheduler {
        NapiScheduler {
            inner: Arc::downgrade(&self.inner),
            wake: Arc::downgrade(&self.wake),
        }
    }
}

/// See [`Napi::scheduler`].
#[derive(Clone)]
pub struct NapiScheduler {
    inner: Weak<NapiInner>,
    wake: Weak<Wake>,
}

impl NapiScheduler {
    /// As [`Napi::schedule`]; nothing once the context is gone.
    pub fn schedule(&self) {
        if let (Some(inner), Some(wake)) = (self.inner.upgrade(), self.wake.upgrade()) {
            schedule(&inner, &wake);
        }
    }
}

fn schedule(inner: &NapiInner, wake: &Wake) {
    wake.scheduled.store(true, Ordering::Release);
    #[cfg(target_os = "none")]
    {
        let _ = inner;
        wake.queue.wake_all();
    }
    // On the host there are no tasks: poll here, unless this is the poll
    // function itself rescheduling.
    #[cfg(not(target_os = "none"))]
    if !wake.running.swap(true, Ordering::AcqRel) {
        while wake.scheduled.swap(false, Ordering::AcqRel) {
            while (inner.poll)(inner.weight) >= inner.weight {}
        }
        wake.running.store(false, Ordering::Release);
    }
}

impl Drop for Napi {
    fn drop(&mut self) {
        // The task holds the context weakly: once it is gone, the task
        // ends at its next wake-up.
        #[cfg(target_os = "none")]
        self.wake.queue.wake_all();
    }
}

/// The task of a NAPI context: poll while there is work, then wait.
#[cfg(target_os = "none")]
fn run(inner: &Weak<NapiInner>, wake: &Wake) {
    loop {
        wake.queue.wait_until(|| {
            (wake.scheduled.load(Ordering::Acquire) || inner.strong_count() == 0).then_some(())
        });
        wake.scheduled.store(false, Ordering::Release);
        let Some(napi) = inner.upgrade() else {
            return;
        };
        while (napi.poll)(napi.weight) >= napi.weight {
            if inner.strong_count() == 1 {
                // Only this task holds it: the driver is going.
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
