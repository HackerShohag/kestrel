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
//!
//! For a driver in a domain, the stack and the tasks are outside, and each
//! call of the driver's operations goes into the domain
//! ([`crate::isolation`]).

pub mod phy;

use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::exchange::Loaned;
use rust_alloc::boxed::Box as HeapBox;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use crate::error::{EADDRNOTAVAIL, EBUSY, EEXIST, EINVAL, ENODEV, EOPNOTSUPP, Error, Result};
use crate::isolation::{Life, Owned, Visit, lend};
use crate::sync::{Mutex, SpinLock};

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

    /// The interface goes up (`ndo_open`). May sleep. An error keeps it
    /// down. A driver in a domain that is back after a fault is asked
    /// again if the interface is up.
    fn open(&self) -> Result {
        Ok(())
    }

    /// The interface goes down, or the device is unregistered
    /// (`ndo_stop`). May sleep.
    fn stop(&self) {}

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

/// Linux's `eth_random_addr`: an address of no maker (bit 1) for one
/// device (bit 0 clear), unlike any given before. Not a secret.
pub fn eth_random_addr() -> [u8; ETH_ALEN] {
    use core::sync::atomic::AtomicU64;
    static STATE: AtomicU64 = AtomicU64::new(0);
    // splitmix64, stirred with the time.
    let mut x = STATE.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
        ^ crate::time::now().as_nanos() as u64;
    x = (x ^ x >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ x >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let mut addr = [0; ETH_ALEN];
    addr.copy_from_slice(&x.to_le_bytes()[..ETH_ALEN]);
    addr[0] = addr[0] & !1 | 2;
    addr
}

fn errno(error: Error) -> kestrel_vfs::Errno {
    kestrel_vfs::Errno(u16::try_from(-error.to_errno()).unwrap_or(5))
}

/// The driver of an [`Adapter`], as the stack calls it: into the driver's
/// domain, if it is in one.
trait Driver: Send + Sync {
    fn open(&self) -> Result;
    fn stop(&self);
    fn start_xmit(&self, frame: Vec<u8>);
    fn set_rx_mode(&self, mode: &RxMode);
    /// `ENODEV` when the driver is gone.
    fn set_mac_address(&self, addr: [u8; ETH_ALEN]) -> Result;
}

struct Ops<T: NetDeviceOps>(Visit<Arc<T>>);

impl<T: NetDeviceOps> Driver for Ops<T> {
    fn open(&self) -> Result {
        self.0.visit(|ops| ops.open()).unwrap_or(Err(ENODEV))
    }

    fn stop(&self) {
        self.0.visit(|ops| ops.stop());
    }

    fn start_xmit(&self, frame: Vec<u8>) {
        if self.0.life().is_none() {
            self.0.visit(move |ops| ops.start_xmit(&frame));
            return;
        }
        // The frame stays the kernel's: the driver looks at it, and it is
        // not lost with the driver.
        let Ok(frame) = lend(frame) else {
            return;
        };
        let view = frame.view();
        self.0
            .visit(move |ops| view.try_with(|frame| ops.start_xmit(frame)));
    }

    fn set_rx_mode(&self, mode: &RxMode) {
        let Ok(mode) = lend(mode.clone()) else {
            return;
        };
        let view = mode.view();
        self.0
            .visit(move |ops| view.try_with(|mode| ops.set_rx_mode(mode)));
    }

    fn set_mac_address(&self, addr: [u8; ETH_ALEN]) -> Result {
        self.0
            .visit(move |ops| ops.set_mac_address(&addr))
            .unwrap_or(Err(ENODEV))
    }
}

/// The [`kestrel_net::Link`] a registered device is to the stack. For a
/// driver in a domain it outlives the driver: while that is down nothing is
/// sent, and the next life of the driver finds it here, with the address
/// and the receive mode the stack gave the device.
struct Adapter {
    /// `None` while the driver is down.
    driver: SpinLock<Option<Arc<dyn Driver>>>,
    /// Whether the driver was asked to open the device. The lock is held
    /// while it opens or stops it.
    opened: Mutex<bool>,
    live_addr_change: bool,
    mac: SpinLock<[u8; ETH_ALEN]>,
    /// The address the driver came with.
    own_mac: SpinLock<[u8; ETH_ALEN]>,
    rx_mode: SpinLock<Option<RxMode>>,
    mtu: usize,
    carrier: AtomicBool,
    stopped: AtomicBool,
    /// Set for a driver that is back: it gets the address and the mode when
    /// its link comes up, as it can take commands then.
    restore: AtomicBool,
}

impl Adapter {
    fn driver(&self) -> Option<Arc<dyn Driver>> {
        self.driver.lock().clone()
    }

    /// The driver is gone, for now or for good.
    fn down(&self) {
        let driver = self.driver.lock().take();
        drop(driver);
        self.carrier.store(false, Ordering::Release);
    }

    /// The driver is back.
    fn up(self: &Arc<Self>, driver: Arc<dyn Driver>, mac: [u8; ETH_ALEN]) {
        *self.own_mac.lock() = mac;
        self.carrier.store(false, Ordering::Release);
        self.stopped.store(false, Ordering::Release);
        self.restore.store(true, Ordering::Release);
        *self.driver.lock() = Some(driver);
        let adapter = self.clone();
        // Not from here: the driver is still in its probe.
        let _ = crate::workqueue::system().try_spawn(crate::alloc::flags::GFP_KERNEL, {
            move || adapter.open_again()
        });
    }

    /// Open the device of a driver that is back, if it was open.
    fn open_again(&self) {
        let opened = self.opened.lock();
        if *opened
            && let Some(driver) = self.driver()
            && let Err(error) = driver.open()
        {
            crate::pr_warn!("net: the device was not opened again: {:?}\n", error);
        }
    }

    /// The device goes: stop it if it is open, and ask nothing of its
    /// driver from then on.
    fn close(&self) {
        let mut opened = self.opened.lock();
        let driver = self.driver.lock().take();
        if core::mem::take(&mut *opened)
            && let Some(driver) = driver
        {
            driver.stop();
        }
    }

    fn carrier_on(self: &Arc<Self>) {
        self.carrier.store(true, Ordering::Release);
        if self.restore.swap(false, Ordering::AcqRel) {
            let adapter = self.clone();
            // Not from here: the driver is in the middle of something.
            let _ = crate::workqueue::system().try_spawn(crate::alloc::flags::GFP_KERNEL, {
                move || adapter.give_back()
            });
        }
    }

    /// Tell a driver that is back what the last one knew.
    fn give_back(&self) {
        let Some(driver) = self.driver() else {
            return;
        };
        let mac = *self.mac.lock();
        if mac != *self.own_mac.lock()
            && let Err(error) = driver.set_mac_address(mac)
        {
            crate::pr_warn!("net: the address was not restored: {:?}\n", error);
        }
        let mode = self.rx_mode.lock().clone();
        if let Some(mode) = mode {
            driver.set_rx_mode(&mode);
        }
    }
}

impl kestrel_net::Link for Adapter {
    fn up_changed(&self, up: &dyn Fn() -> bool) -> kestrel_vfs::Result<()> {
        let mut opened = self.opened.lock();
        let up = up();
        if up == *opened {
            return Ok(());
        }
        match self.driver() {
            Some(driver) if up => driver.open().map_err(errno)?,
            Some(driver) => driver.stop(),
            // While it is down: it is asked when it is back.
            None => {}
        }
        *opened = up;
        Ok(())
    }

    fn transmit(&self, frame: Vec<u8>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if let Some(driver) = self.driver() {
            driver.start_xmit(frame);
        }
    }

    fn mac(&self) -> [u8; ETH_ALEN] {
        *self.mac.lock()
    }

    fn mtu(&self) -> usize {
        self.mtu
    }

    fn carrier(&self) -> bool {
        self.carrier.load(Ordering::Acquire) && self.driver.lock().is_some()
    }

    fn set_rx_mode(&self, mode: &RxMode) {
        *self.rx_mode.lock() = Some(mode.clone());
        if let Some(driver) = self.driver() {
            driver.set_rx_mode(mode);
        }
    }

    fn set_mac(&self, mac: [u8; ETH_ALEN], up: bool) -> kestrel_vfs::Result<()> {
        // eth_prepare_mac_addr_change.
        if !self.live_addr_change && up {
            return Err(errno(EBUSY));
        }
        if !is_valid_ether_addr(&mac) {
            return Err(errno(EADDRNOTAVAIL));
        }
        let driver = self.driver().ok_or(errno(ENODEV))?;
        driver.set_mac_address(mac).map_err(errno)?;
        *self.mac.lock() = mac;
        Ok(())
    }
}

/// A device's interface, listed until its driver unregisters it.
struct Listed {
    /// Whose it is: a driver's domain ([`Life::home`]), whose next life
    /// may take it over.
    home: Option<u64>,
    template: String,
    adapter: Arc<Adapter>,
    registration: Arc<kestrel_net::device::Registration>,
}

static LISTED: SpinLock<Vec<Listed>> = SpinLock::__new(Vec::new());

/// Take the interfaces `which` picks away from the stack.
fn unlist(which: impl Fn(&Listed) -> bool) {
    let gone: Vec<Listed> = {
        let mut listed = LISTED.lock();
        let (gone, kept) = core::mem::take(&mut *listed)
            .into_iter()
            .partition(|entry| which(entry));
        *listed = kept;
        gone
    };
    // Outside the lock: the stack lets go of routes and connections.
    for entry in &gone {
        entry.adapter.down();
    }
    drop(gone);
}

/// The driver domain `home` is given up: its interfaces go.
#[cfg(target_os = "none")]
pub(crate) fn abandon(home: u64) {
    unlist(|entry| entry.home == Some(home));
}

/// The kernel's side of a [`NetDevice`].
struct Inner {
    adapter: Arc<Adapter>,
    receiver: kestrel_net::device::Receiver,
    name: String,
}

/// A registered network device (what a driver's `struct net_device *`
/// is): cheap to clone, and harmless once the device is gone.
#[derive(Clone)]
pub struct NetDevice {
    name: Arc<str>,
    inner: Arc<Owned<Inner>>,
}

impl NetDevice {
    /// Its name (`eth0`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A frame arrived (`netif_receive_skb`). Call it from a task (NAPI's)
    /// with none of the driver's transmit locks held: the stack may answer
    /// through `start_xmit` before this returns.
    pub fn receive(&self, frame: &[u8]) {
        self.inner.with(|inner| inner.receiver.receive(frame));
    }

    /// The link is up (`netif_carrier_on`).
    pub fn carrier_on(&self) {
        self.inner.with(|inner| inner.adapter.carrier_on());
    }

    /// The link is down (`netif_carrier_off`): nothing is sent.
    pub fn carrier_off(&self) {
        self.set(|adapter| &adapter.carrier, false);
    }

    /// Whether the link is up (`netif_carrier_ok`).
    pub fn carrier_ok(&self) -> bool {
        self.get(|adapter| &adapter.carrier)
    }

    /// The transmit queue is full (`netif_stop_queue`): frames are
    /// dropped until [`NetDevice::wake_queue`].
    pub fn stop_queue(&self) {
        self.set(|adapter| &adapter.stopped, true);
    }

    /// There is room again (`netif_wake_queue`).
    pub fn wake_queue(&self) {
        self.set(|adapter| &adapter.stopped, false);
    }

    /// Whether the queue is stopped (`netif_queue_stopped`).
    pub fn queue_stopped(&self) -> bool {
        self.get(|adapter| &adapter.stopped)
    }

    /// The device moved (to another host, after a migration): the stack
    /// tells the neighbours where it is (`netdev_notify_peers`).
    pub fn notify_peers(&self) {
        self.inner.with(|inner| inner.receiver.notify_peers());
    }

    fn set(&self, which: impl FnOnce(&Adapter) -> &AtomicBool, value: bool) {
        self.inner
            .with(|inner| which(&inner.adapter).store(value, Ordering::Release));
    }

    fn get(&self, which: impl FnOnce(&Adapter) -> &AtomicBool) -> bool {
        self.inner
            .with(|inner| which(&inner.adapter).load(Ordering::Acquire))
            .unwrap_or(false)
    }
}

/// A device's registration: dropping it unregisters the device
/// (`unregister_netdev`).
pub struct Registration {
    device: NetDevice,
    /// Lends the operations to the kernel; dropped with this.
    _ops: HeapBox<dyn Send + Sync>,
}

impl Registration {
    /// The device.
    pub fn device(&self) -> &NetDevice {
        &self.device
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.device.inner.with(|inner| {
            inner.adapter.close();
            unlist(|entry| Arc::ptr_eq(&entry.adapter, &inner.adapter));
        });
    }
}

/// Register a device with `ops`, its hardware address `mac` and MTU
/// `mtu`, named after `template` (`eth%d`). Its carrier starts off, as
/// Linux's does until the driver says otherwise.
///
/// `ops` must not hold the [`Registration`], which holds `ops`.
///
/// A driver that is back after a fault gets the interface it had.
pub fn register_netdev<T: NetDeviceOps>(
    template: &str,
    mac: [u8; ETH_ALEN],
    mtu: usize,
    ops: Arc<T>,
) -> Result<Registration> {
    let life = Life::current();
    let lent = lend(ops)?;
    let ops = Visit::to(&lent);
    let inner = Owned::make(|| {
        let driver: Arc<dyn Driver> = Arc::new(Ops(ops));
        let home = life.as_ref().map(Life::home);
        let (adapter, registration) =
            match home.and_then(|home| take_over(home, template, mtu, &driver, mac)) {
                Some(found) => found,
                None => list(home, template, T::LIVE_ADDR_CHANGE, mtu, driver, mac)?,
            };
        if let Some(life) = &life {
            let adapter = adapter.clone();
            life.on_over(move || adapter.down());
        }
        let receiver = registration.receiver();
        let name = String::from(registration.name());
        Ok(Inner {
            adapter,
            receiver,
            name,
        })
    })?;
    // The driver's own copy, by way of its stack: a string made by the
    // kernel would be lost with the driver.
    let mut text = [0; 64];
    let len = inner
        .with(|inner| {
            let name = inner.name.as_bytes();
            let len = name.len().min(text.len());
            text[..len].copy_from_slice(&name[..len]);
            len
        })
        .ok_or(ENODEV)?;
    let name = core::str::from_utf8(&text[..len]).map_err(|_| EINVAL)?;
    Ok(Registration {
        device: NetDevice {
            name: Arc::from(name),
            inner: Arc::new(inner),
        },
        _ops: HeapBox::new(lent),
    })
}

type Interface = (Arc<Adapter>, Arc<kestrel_net::device::Registration>);

/// Give the interface that an earlier life of the driver in `home` had to
/// `driver`, if there is one without a driver.
fn take_over(
    home: u64,
    template: &str,
    mtu: usize,
    driver: &Arc<dyn Driver>,
    mac: [u8; ETH_ALEN],
) -> Option<Interface> {
    let found = LISTED
        .lock()
        .iter()
        .find(|entry| {
            entry.home == Some(home)
                && entry.template == template
                && entry.adapter.mtu == mtu
                && entry.adapter.driver.lock().is_none()
        })
        .map(|entry| (entry.adapter.clone(), entry.registration.clone()))?;
    found.0.up(driver.clone(), mac);
    Some(found)
}

/// Make a new interface.
fn list(
    home: Option<u64>,
    template: &str,
    live_addr_change: bool,
    mtu: usize,
    driver: Arc<dyn Driver>,
    mac: [u8; ETH_ALEN],
) -> Result<Interface> {
    let adapter = Arc::new(Adapter {
        driver: SpinLock::__new(Some(driver)),
        opened: Mutex::__new(false),
        live_addr_change,
        mac: SpinLock::__new(mac),
        own_mac: SpinLock::__new(mac),
        rx_mode: SpinLock::__new(None),
        mtu,
        carrier: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        restore: AtomicBool::new(false),
    });
    let registration =
        Arc::new(kestrel_net::device::register(template, adapter.clone()).ok_or(EEXIST)?);
    LISTED.lock().push(Listed {
        home,
        template: template.into(),
        adapter: adapter.clone(),
        registration: registration.clone(),
    });
    Ok((adapter, registration))
}

/// The poll function of a [`Napi`]: takes up to `budget` frames and
/// returns how many it took.
pub type Poll = HeapBox<dyn Fn(usize) -> usize + Send + Sync>;

/// Wake-ups of a [`Napi`]'s task, which is the kernel's as they are.
struct Wake {
    scheduled: AtomicBool,
    /// The context is gone, or its driver: the task is to end.
    ended: AtomicBool,
    /// Set while the host's stand-in runs the poll function.
    #[cfg(not(target_os = "none"))]
    running: AtomicBool,
    #[cfg(target_os = "none")]
    queue: crate::sync::WaitQueue,
}

impl Wake {
    fn end(&self) {
        self.ended.store(true, Ordering::Release);
        #[cfg(target_os = "none")]
        self.queue.wake_all();
    }
}

struct NapiInner {
    weight: usize,
    poll: Poll,
}

/// A NAPI context (Linux's `struct napi_struct`): see the module's
/// documentation. Dropping it ends its task (`netif_napi_del`).
pub struct Napi {
    inner: Arc<NapiInner>,
    /// What the task polls through, so that dropping the context ends it.
    _lent: Loaned<Arc<NapiInner>>,
    wake: Arc<Owned<Arc<Wake>>>,
}

impl Napi {
    /// A context that runs `poll` with `weight` as its budget
    /// (`netif_napi_add_weight`), on a kernel task called `name`.
    pub fn new(name: &'static str, weight: usize, poll: Poll) -> Result<Napi> {
        let inner = Arc::new(NapiInner {
            weight: weight.max(1),
            poll,
        });
        let lent = lend(inner.clone())?;
        let wake = Owned::make(|| {
            Ok(Arc::new(Wake {
                scheduled: AtomicBool::new(false),
                ended: AtomicBool::new(false),
                #[cfg(not(target_os = "none"))]
                running: AtomicBool::new(false),
                #[cfg(target_os = "none")]
                queue: crate::sync::WaitQueue::new(),
            }))
        })?;
        #[cfg(target_os = "none")]
        {
            let context = Visit::to(&lent);
            wake.with(move |wake| {
                if let Some(life) = context.life() {
                    let wake = wake.clone();
                    life.on_over(move || wake.end());
                }
                let wake = wake.clone();
                kestrel_sched::spawn(name, move || run(&context, &wake))
            })
            .flatten()
            .ok_or(crate::error::ENOMEM)?;
        }
        #[cfg(not(target_os = "none"))]
        let _ = name;
        Ok(Napi {
            inner,
            _lent: lent,
            wake: Arc::new(wake),
        })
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
    wake: Weak<Owned<Arc<Wake>>>,
}

impl NapiScheduler {
    /// As [`Napi::schedule`]; nothing once the context is gone.
    pub fn schedule(&self) {
        if let (Some(inner), Some(wake)) = (self.inner.upgrade(), self.wake.upgrade()) {
            schedule(&inner, &wake);
        }
    }
}

fn schedule(inner: &NapiInner, wake: &Owned<Arc<Wake>>) {
    #[cfg(target_os = "none")]
    {
        let _ = inner;
        wake.with(|wake| {
            wake.scheduled.store(true, Ordering::Release);
            wake.queue.wake_all();
        });
    }
    // On the host there are no tasks: poll here, unless this is the poll
    // function itself rescheduling.
    #[cfg(not(target_os = "none"))]
    wake.with(|wake| {
        wake.scheduled.store(true, Ordering::Release);
        if !wake.running.swap(true, Ordering::AcqRel) {
            while wake.scheduled.swap(false, Ordering::AcqRel) {
                while (inner.poll)(inner.weight) >= inner.weight {}
            }
            wake.running.store(false, Ordering::Release);
        }
    });
}

impl Drop for Napi {
    fn drop(&mut self) {
        self.wake.with(|wake| wake.end());
    }
}

/// The task of a NAPI context: poll while there is work, then wait. Each
/// poll is a call into the driver's domain.
#[cfg(target_os = "none")]
fn run(context: &Visit<Arc<NapiInner>>, wake: &Wake) {
    let ended = || wake.ended.load(Ordering::Acquire);
    loop {
        wake.queue
            .wait_until(|| (wake.scheduled.load(Ordering::Acquire) || ended()).then_some(()));
        wake.scheduled.store(false, Ordering::Release);
        loop {
            if ended() {
                return;
            }
            match context.visit(|napi| (napi.poll)(napi.weight) >= napi.weight) {
                Some(true) => {}
                Some(false) => break,
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests;
