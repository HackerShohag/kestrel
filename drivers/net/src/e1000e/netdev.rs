// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/netdev.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The network device: up and down, frames, interrupts, and the watchdog
//! that follows the link.
//!
//! Two locks order everything. [`Adapter::hw`] may sleep and is held by
//! whoever reconfigures the card: open, stop, a reset, the watchdog, the
//! receive filter. [`Adapter::up`] is the opposite of Linux's
//! `__E1000_DOWN`; interrupts are turned on only with it held and true, so
//! once [`Adapter::down`] has made it false they stay off. The rings have
//! their own locks, for the paths that move frames.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kernel::device;
use kernel::dma::DmaDevice;
use kernel::error::code::EIO;
use kernel::irq::IrqReturn;
use kernel::net::{ETH_ALEN, NapiScheduler, NetDevice, NetDeviceOps, NetdevTx, RxMode};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Mutex, SpinLock};
use kernel::time::{Delta, Instant, Monotonic};
use kernel::workqueue::Work;

use super::hw::{Hw, Info, MacType, Regs, flag, sleep_us};
use super::mac::{RAR_ENTRIES, VLAN_FILTER_TBL_SIZE};
use super::regs::{
    DELAY_FPD, IVAR_INT_ALLOC_VALID, RXCSUM_TUOFL, RXDCTL_DMA_BURST_ENABLE, TARC_SPEED_MODE, ctrl,
    ctrl_ext, desc, icr, rctl, reg, rfctl, status, tctl, txdctl,
};
use super::ring::{COUNT, RxRing, TxRing};

/// The longest frame: header, VLAN tag, payload and check sequence.
const MAX_FRAME: u32 = 1522;
const ETH_P_8021Q: u32 = 0x8100;

/// `TxIntDelay`, `TxAbsIntDelay`, and `RxIntDelay` and `RxAbsIntDelay`
/// without and with [`flag::DMA_BURST`], in 1.024 us.
const TX_INT_DELAY: u32 = 8;
const TX_ABS_INT_DELAY: u32 = 32;
const RX_INT_DELAY: (u32, u32) = (0, 8);
const RX_INT_DELAY_BURST: (u32, u32) = (0x20, 0x20);

/// Fewer free descriptors than this stop the queue: the tail must not
/// touch the head.
const TX_STOP_THRESHOLD: usize = 3;
/// `TX_WAKE_THRESHOLD`.
const TX_WAKE_THRESHOLD: usize = 32;

const WATCHDOG_PERIOD: Delta = Delta::from_secs(2);

/// How the card interrupts (`adapter->int_mode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntMode {
    Legacy,
    Msi,
    /// Vector 0 is for receiving, 1 for transmitting, 2 for the rest.
    MsiX,
}

/// `enum latency_range`, without the lowest: the default mode of
/// throttling (`itr_setting` 3) never uses it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Latency {
    Low,
    Bulk,
}

impl Latency {
    /// By what one poll moved (`e1000_update_itr`).
    pub fn update(self, packets: usize, bytes: usize) -> Latency {
        if packets == 0 {
            return self;
        }
        match self {
            Latency::Low if bytes > 10_000 => {
                if packets < 10 || bytes / packets > 1200 {
                    Latency::Bulk
                } else {
                    Latency::Low
                }
            }
            Latency::Low if bytes / packets > 2000 => Latency::Bulk,
            Latency::Bulk if bytes > 25_000 && packets > 35 => Latency::Low,
            Latency::Bulk if bytes < 6000 => Latency::Low,
            same => same,
        }
    }

    fn interrupts_per_second(self) -> u32 {
        match self {
            Latency::Low => 20_000,
            Latency::Bulk => 4000,
        }
    }
}

/// Interrupts a second in the unit of the throttling registers, 256 ns.
fn itr_register(per_second: u32) -> u32 {
    1_000_000_000 / (per_second.max(1) * 256)
}

/// How often the card may interrupt.
struct Throttle {
    itr: u32,
    rx: Latency,
    tx: Latency,
    /// What was moved since the last interrupt: packets and bytes.
    received: (usize, usize),
    sent: (usize, usize),
    /// `rx_ring->set_itr`: the receive vector's register is to be written
    /// at its next interrupt.
    pending: bool,
}

impl Throttle {
    /// `e1000_set_itr`: the new rate, if it changes.
    fn update(&mut self, gigabit: bool) -> Option<u32> {
        let wanted = if gigabit {
            self.tx = self.tx.update(self.sent.0, self.sent.1);
            self.rx = self.rx.update(self.received.0, self.received.1);
            self.rx.max(self.tx).interrupts_per_second()
        } else {
            4000
        };
        if wanted == self.itr {
            return None;
        }
        // Up in steps, to lean towards bulk.
        self.itr = if wanted > self.itr {
            (self.itr + (wanted >> 2)).min(wanted)
        } else {
            wanted
        };
        Some(self.itr)
    }
}

/// What the watchdog remembers from one run to the next.
#[derive(Default)]
struct Watch {
    phy_hang_count: u32,
    /// The oldest frame was too old the last time as well
    /// (`tx_hang_recheck`).
    tx_hung: bool,
}

/// `struct e1000_adapter`.
pub struct Adapter {
    dev: ARef<device::Device>,
    dma: DmaDevice,
    regs: Arc<Regs>,
    flags: u32,
    mac: MacType,
    pba: u32,
    mode: IntMode,
    hw: Mutex<Hw>,
    up: SpinLock<bool>,
    get_link_status: Arc<AtomicBool>,
    tx: SpinLock<Option<TxRing>>,
    rx: SpinLock<Option<RxRing>>,
    throttle: SpinLock<Throttle>,
    watch: SpinLock<Watch>,
    /// The link runs at 1000 Mbit/s.
    gigabit: AtomicBool,
    /// `tx_timeout_factor`, in milliseconds.
    tx_timeout: AtomicU64,
    /// What transmit timestamps count from.
    epoch: Instant<Monotonic>,
    rx_mode: SpinLock<RxMode>,
    /// The VLANs received: `VFTA`.
    vlans: SpinLock<[u32; VLAN_FILTER_TBL_SIZE]>,
    napi: SpinLock<Option<NapiScheduler>>,
    netdev: SpinLock<Option<NetDevice>>,
    watchdog: Work,
}

impl Adapter {
    pub fn new(
        dev: ARef<device::Device>,
        dma: DmaDevice,
        hw: Hw,
        info: &'static Info,
        mode: IntMode,
    ) -> Arc<Adapter> {
        let mut vlans = [0; VLAN_FILTER_TBL_SIZE];
        // Frames with a priority but no VLAN have the number 0.
        vlans[0] = 1;
        Arc::new_cyclic(|adapter: &Weak<Adapter>| Adapter {
            dev,
            dma,
            regs: hw.regs.clone(),
            flags: info.flags,
            mac: info.mac,
            pba: info.pba,
            mode,
            up: SpinLock::__new(false),
            get_link_status: hw.get_link_status.clone(),
            hw: Mutex::__new(hw),
            tx: SpinLock::__new(None),
            rx: SpinLock::__new(None),
            throttle: SpinLock::__new(Throttle {
                itr: 20_000,
                rx: Latency::Low,
                tx: Latency::Low,
                received: (0, 0),
                sent: (0, 0),
                pending: false,
            }),
            watch: SpinLock::__new(Watch::default()),
            gigabit: AtomicBool::new(false),
            tx_timeout: AtomicU64::new(1000),
            epoch: Instant::now(),
            rx_mode: SpinLock::__new(RxMode::default()),
            vlans: SpinLock::__new(vlans),
            napi: SpinLock::__new(None),
            netdev: SpinLock::__new(None),
            watchdog: Work::new({
                let adapter = adapter.clone();
                move || {
                    if let Some(adapter) = adapter.upgrade() {
                        adapter.watchdog_task();
                    }
                }
            }),
        })
    }

    /// The interface and the poll task, once they are there.
    pub fn attach(&self, netdev: Option<NetDevice>, napi: Option<NapiScheduler>) {
        let listed = netdev.is_some();
        *self.netdev.lock() = netdev;
        *self.napi.lock() = napi;
        if listed {
            // It may be up already, after a restart above all: then the
            // watchdog may have run in vain, with no interface to tell.
            self.link_changed();
        }
    }

    /// End the watchdog for good. Not with [`Adapter::hw`] held, which it
    /// takes.
    pub fn end_watchdog(&self) {
        self.watchdog.disable_sync();
    }

    fn netdev(&self) -> Option<NetDevice> {
        self.netdev.lock().clone()
    }

    fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_millis().max(0) as u64
    }

    /// `e1000e_reset`: the card as after power-on, then set up again.
    /// `running` is false if the interface is down: the PHY then rests.
    pub fn reset(&self, hw: &mut Hw, running: bool) {
        hw.write(reg::PBA, self.pba);
        // 90% of the receive buffer, or all but one frame of it.
        let bytes = self.pba << 10;
        hw.fc.high_water = (bytes * 9 / 10).min(bytes - MAX_FRAME) & 0xfff8;
        hw.fc.low_water = hw.fc.high_water - 8;
        if let Some(mode) = hw.fc.requested_mode {
            hw.fc.current_mode = mode;
        }

        if hw.reset_hw().is_err() {
            kernel::dev_err!(&*self.dev, "the card does not come out of its reset\n");
        }
        if hw.has(flag::HAS_AMT) {
            hw.set_hw_control(true);
        }
        hw.write(reg::WUC, 0);
        if hw.init_hw().is_err() {
            kernel::dev_err!(&*self.dev, "Hardware Error\n");
        }
        hw.write(reg::VET, ETH_P_8021Q);
        hw.reset_adaptive();
        if !running {
            hw.power_down_phy();
        }
        if hw.has(flag::HAS_SMART_POWER_DOWN) {
            // It would slow the link's start down.
            hw.disable_smart_power_down();
        }
    }

    /// The reset of `e1000_probe`: the card is ready, and rests until the
    /// interface goes up.
    pub fn first_reset(&self) {
        let mut hw = self.hw.lock();
        if !hw.has(flag::HAS_AMT) {
            hw.set_hw_control(true);
        }
        self.reset(&mut hw, false);
    }

    /// `e1000_configure` and the rest of `e1000e_up`; the card was reset.
    fn start(&self, hw: &mut Hw) {
        self.apply_rx_mode(hw);
        // The reset cleared the table.
        for (n, vlans) in self.vlans.lock().iter().enumerate() {
            if *vlans != 0 {
                hw.write(reg::VFTA + 4 * n, *vlans);
            }
        }
        if hw.mng_pass_thru() {
            hw.init_manageability_pt();
        }
        self.configure_tx(hw);
        self.configure_rx(hw);

        let mut up = self.up.lock();
        *up = true;
        if self.mode == IntMode::MsiX {
            self.configure_msix();
        }
        self.irq_enable(&up);
        // The watchdog starts the transmitter once there is a link.
        self.get_link_status.store(true, Ordering::Release);
        self.regs.write(
            reg::ICS,
            match self.mode {
                IntMode::MsiX => icr::LSC | icr::OTHER,
                _ => icr::LSC,
            },
        );
    }

    /// `e1000e_down`: nothing moves any more, and the card is reset.
    fn down(&self, hw: &mut Hw, running: bool) {
        *self.up.lock() = false;
        let netdev = self.netdev();
        if let Some(netdev) = &netdev {
            netdev.carrier_off();
        }
        if !self.has(flag::NO_DISABLE_RX) {
            hw.update(reg::RCTL, |rctl| rctl & !rctl::EN);
        }
        if let Some(netdev) = &netdev {
            netdev.stop_queue();
        }
        hw.update(reg::TCTL, |tctl| tctl & !tctl::EN);
        // Both have to finish.
        hw.flush();
        sleep_us(10_000);
        self.irq_disable();
        self.watchdog.disable();
        self.watchdog.enable();
        self.flush_descriptors();
        self.gigabit.store(false, Ordering::Release);
        self.reset(hw, running);
        // Only now: until the reset, the card could write to them.
        if let Some(tx) = &mut *self.tx.lock() {
            tx.reset();
        }
        if let Some(rx) = &mut *self.rx.lock() {
            rx.reset();
        }
    }

    /// `e1000e_reinit_locked`.
    fn reinit(&self, hw: &mut Hw) {
        self.down(hw, true);
        self.start(hw);
    }

    /// `e1000_irq_enable`; only while up.
    fn irq_enable(&self, up: &bool) {
        if !*up {
            return;
        }
        let causes = if self.mode == IntMode::MsiX {
            self.regs.write(reg::EIAC_82574, icr::RXQ0 | icr::TXQ0);
            icr::RXQ0 | icr::TXQ0 | icr::OTHER | icr::OTHER_MASK
        } else {
            icr::ENABLE_MASK
        };
        self.regs.write(reg::IMS, causes);
        self.regs.flush();
    }

    /// `e1000_irq_disable`.
    fn irq_disable(&self) {
        self.regs.write(reg::IMC, !0);
        if self.mode == IntMode::MsiX {
            self.regs.write(reg::EIAC_82574, 0);
        }
        self.regs.flush();
    }

    /// Turn `causes` on again after an interrupt for them.
    fn unmask(&self, causes: u32) {
        let up = self.up.lock();
        if *up {
            self.regs.write(reg::IMS, causes);
        }
    }

    /// `e1000_configure_msix`.
    fn configure_msix(&self) {
        let regs = &self.regs;
        if self.mac == MacType::M82574 {
            // Interrupts without a cause otherwise.
            regs.update(reg::RFCTL, |value| value | rfctl::ACK_DIS);
        }
        let itr = itr_register(self.throttle.lock().itr);
        let mut ivar = 0;
        for vector in 0..3 {
            // Transmitting is not throttled.
            regs.write(reg::eitr_82574(vector), if vector == 1 { 1 } else { itr });
            ivar |= (IVAR_INT_ALLOC_VALID | vector as u32) << (8 * vector);
        }
        // Interrupt for transmits on every write back.
        regs.write(reg::IVAR, ivar | 1 << 31);
        regs.update(reg::CTRL_EXT, |value| {
            value & !ctrl_ext::IAME | ctrl_ext::PBA_CLR | ctrl_ext::EIAME
        });
        regs.flush();
    }

    /// `e1000_configure_tx`.
    fn configure_tx(&self, hw: &Hw) {
        if let Some(tx) = &mut *self.tx.lock() {
            let base = tx.dma_address();
            hw.write(reg::TDBAL, base as u32);
            hw.write(reg::TDBAH, (base >> 32) as u32);
            hw.write(reg::TDLEN, (COUNT * desc::LEN) as u32);
            hw.write(reg::TDH, 0);
            hw.write(reg::TDT, 0);
            tx.start();
        }
        hw.write(reg::TIDV, TX_INT_DELAY);
        hw.write(reg::TADV, TX_ABS_INT_DELAY);
        if self.has(flag::DMA_BURST) {
            hw.update(reg::txdctl(0), |value| {
                value & !(txdctl::PTHRESH | txdctl::HTHRESH | txdctl::WTHRESH)
                    | txdctl::DMA_BURST_ENABLE
            });
        }
        // An erratum: the same for both queues.
        hw.write(reg::txdctl(1), hw.read(reg::txdctl(0)));
        if self.has(flag::TARC_SPEED_MODE_BIT) {
            // Off again if the link is not at a gigabit.
            hw.update(reg::tarc(0), |tarc| tarc | TARC_SPEED_MODE);
        }
        hw.update(reg::TCTL, |tctl| {
            tctl & !tctl::CT | tctl::PSP | tctl::RTLC | tctl::COLLISION_THRESHOLD
        });
        hw.config_collision_dist();
    }

    /// `e1000_setup_rctl` and `e1000_configure_rx`.
    fn configure_rx(&self, hw: &Hw) {
        // Buffers of 2048 bytes, no long frames, no check sequence.
        let control = hw.read(reg::RCTL)
            & !(rctl::MO_MASK | rctl::SBP | rctl::LPE | rctl::SZ_MASK | rctl::BSEX)
            | rctl::EN
            | rctl::BAM
            | rctl::SECRC;
        hw.update(reg::RFCTL, |value| value | rfctl::EXTEN);
        hw.write(
            reg::RCTL,
            if self.has(flag::NO_DISABLE_RX) {
                control
            } else {
                control & !rctl::EN
            },
        );
        hw.flush();
        sleep_us(10_000);

        let (delay, absolute) = if self.has(flag::DMA_BURST) {
            hw.write(reg::rxdctl(0), RXDCTL_DMA_BURST_ENABLE);
            hw.write(reg::rxdctl(1), RXDCTL_DMA_BURST_ENABLE);
            RX_INT_DELAY_BURST
        } else {
            RX_INT_DELAY
        };
        hw.write(reg::RDTR, delay);
        hw.write(reg::RADV, absolute);
        self.write_itr(self.throttle.lock().itr);
        // Reading ICR masks interrupts.
        hw.write(reg::IAM, !0);
        hw.update(reg::CTRL_EXT, |value| value | ctrl_ext::IAME);
        hw.flush();

        let mut rx = self.rx.lock();
        if let Some(rx) = &mut *rx {
            let base = rx.dma_address();
            hw.write(reg::RDBAL, base as u32);
            hw.write(reg::RDBAH, (base >> 32) as u32);
            hw.write(reg::RDLEN, (COUNT * desc::LEN) as u32);
            hw.write(reg::RDH, 0);
            hw.write(reg::RDT, 0);
        }
        hw.update(reg::RXCSUM, |value| value & !RXCSUM_TUOFL);
        hw.write(reg::RCTL, control);
        if let Some(rx) = &mut *rx {
            rx.start(&self.regs);
        }
    }

    /// `e1000e_write_itr`.
    fn write_itr(&self, per_second: u32) {
        let value = itr_register(per_second);
        if self.mode == IntMode::MsiX {
            for vector in 0..3 {
                self.regs.write(reg::eitr_82574(vector), value);
            }
        } else {
            self.regs.write(reg::ITR, value);
        }
    }

    /// `e1000e_set_rx_mode`.
    fn apply_rx_mode(&self, hw: &Hw) {
        let mode = self.rx_mode.lock().clone();
        let mut control = hw.read(reg::RCTL) & !(rctl::UPE | rctl::MPE);
        if mode.promisc {
            control |= rctl::UPE | rctl::MPE;
            control &= !(rctl::VFE | rctl::CFIEN);
        } else {
            if mode.allmulti {
                control |= rctl::MPE;
            } else {
                hw.update_mc_addr_list(&mode.multicast);
            }
            control = control & !rctl::CFIEN | rctl::VFE;
            // e1000e_write_uc_addr_list: the first entry is the card's own
            // address, and the 82571 may need the last.
            let free = RAR_ENTRIES - 1 - usize::from(self.has(flag::RESET_OVERWRITES_LAA));
            if mode.unicast.len() > free {
                control |= rctl::UPE;
            } else {
                let mut entries = (1..=free).rev();
                for (addr, index) in mode.unicast.iter().zip(&mut entries) {
                    hw.rar_set(index, addr);
                }
                for index in entries {
                    hw.rar_clear(index);
                }
                hw.flush();
            }
        }
        hw.write(reg::RCTL, control);
        // Kestrel takes frames with their tags.
        hw.update(reg::CTRL, |ctrl| ctrl & !ctrl::VME);
    }

    /// `e1000e_flush_descriptors`: have the card write back what it holds.
    /// Twice, as the first may come too early.
    fn flush_descriptors(&self) {
        if !self.has(flag::DMA_BURST) {
            return;
        }
        for _ in 0..2 {
            self.regs.write(reg::TIDV, TX_INT_DELAY | DELAY_FPD);
            self.regs.write(reg::RDTR, RX_INT_DELAY_BURST.0 | DELAY_FPD);
            self.regs.flush();
        }
    }

    /// The link changed: the watchdog looks at once.
    fn link_changed(&self) {
        self.get_link_status.store(true, Ordering::Release);
        let up = self.up.lock();
        if *up {
            self.watchdog.reschedule_after(Delta::ZERO);
        }
    }

    fn schedule_napi(&self) {
        if let Some(napi) = &*self.napi.lock() {
            napi.schedule();
        }
    }

    /// `e1000_intr` and `e1000_intr_msi`.
    pub fn interrupt(&self) -> IrqReturn {
        // This also masks them.
        let causes = self.regs.read(reg::ICR);
        if self.mode == IntMode::Legacy
            && (causes == 0 || causes == !0 || causes & icr::INT_ASSERTED == 0 || !*self.up.lock())
        {
            // Another device's: the line is shared.
            return IrqReturn::None;
        }
        if causes & icr::LSC != 0 {
            self.link_changed();
        }
        self.schedule_napi();
        IrqReturn::Handled
    }

    /// `e1000_intr_msix_rx`.
    pub fn interrupt_rx(&self) -> IrqReturn {
        {
            // What the last poll found the rate should be.
            let mut throttle = self.throttle.lock();
            if core::mem::take(&mut throttle.pending) {
                self.regs
                    .write(reg::eitr_82574(0), itr_register(throttle.itr));
            }
        }
        self.schedule_napi();
        IrqReturn::Handled
    }

    /// `e1000_intr_msix_tx`.
    pub fn interrupt_tx(&self) -> IrqReturn {
        self.clean_tx();
        self.unmask(icr::TXQ0);
        IrqReturn::Handled
    }

    /// `e1000_msix_other`.
    pub fn interrupt_other(&self) -> IrqReturn {
        let causes = self.regs.read(reg::ICR);
        // Reading took the queues' causes too: raise them again.
        let queues = causes & (icr::RXQ0 | icr::TXQ0);
        if queues != 0 {
            self.regs.write(reg::ICS, queues);
        }
        if causes & icr::LSC != 0 {
            self.link_changed();
        }
        self.unmask(icr::OTHER | icr::OTHER_MASK);
        IrqReturn::Handled
    }

    /// Take sent frames back, and wake the queue if there is room again.
    fn clean_tx(&self) {
        let netdev = self.netdev();
        let mut ring = self.tx.lock();
        let Some(tx) = &mut *ring else {
            return;
        };
        let cleaned = tx.clean();
        if cleaned.packets > 0 {
            if tx.unused() >= TX_WAKE_THRESHOLD
                && let Some(netdev) = &netdev
                && netdev.carrier_ok()
                && netdev.queue_stopped()
                && *self.up.lock()
            {
                netdev.wake_queue();
            }
            let mut throttle = self.throttle.lock();
            throttle.sent.0 += cleaned.packets;
            throttle.sent.1 += cleaned.bytes;
        }
    }

    /// `e1000e_poll`.
    pub fn poll(&self, budget: usize) -> usize {
        if self.mode != IntMode::MsiX {
            self.clean_tx();
        }
        let mut frames = Vec::new();
        let done = match &mut *self.rx.lock() {
            Some(rx) => rx.clean(&self.regs, budget, &mut frames),
            None => 0,
        };
        // With no lock held: the stack may answer before this returns.
        if let Some(netdev) = self.netdev() {
            for frame in &frames {
                netdev.receive(frame);
            }
        }
        {
            let mut throttle = self.throttle.lock();
            throttle.received.0 += frames.len();
            throttle.received.1 += frames.iter().map(|frame| frame.len()).sum::<usize>();
        }
        if done == budget {
            return done;
        }
        self.set_itr();
        self.unmask(if self.mode == IntMode::MsiX {
            icr::RXQ0
        } else {
            icr::ENABLE_MASK
        });
        done
    }

    fn set_itr(&self) {
        let mut throttle = self.throttle.lock();
        let changed = throttle.update(self.gigabit.load(Ordering::Acquire));
        (throttle.received, throttle.sent) = ((0, 0), (0, 0));
        if let Some(itr) = changed {
            if self.mode == IntMode::MsiX {
                throttle.pending = true;
            } else {
                drop(throttle);
                self.write_itr(itr);
            }
        }
    }

    /// `e1000_watchdog_task`, every two seconds and when the link changes.
    fn watchdog_task(&self) {
        let mut hw = self.hw.lock();
        let hw = &mut *hw;
        let Some(netdev) = self.netdev() else {
            return;
        };
        if !*self.up.lock() {
            return;
        }
        let link = hw.has_link();
        match (link, netdev.carrier_ok()) {
            (true, false) => self.link_up(hw, &netdev),
            (false, true) => {
                self.gigabit.store(false, Ordering::Release);
                kernel::dev_info!(&*self.dev, "{}: NIC Link is Down\n", netdev.name());
                netdev.carrier_off();
                netdev.stop_queue();
            }
            _ => {}
        }

        // Both counters clear when they are read.
        let (packets, collisions) = (hw.read(reg::TPT), hw.read(reg::COLC));

        // Without a link the card sends nothing, so queued frames would stay
        // for ever.
        let queued = self
            .tx
            .lock()
            .as_ref()
            .is_some_and(|tx| tx.unused() + 1 < COUNT);
        if !netdev.carrier_ok() && queued {
            self.reinit(hw);
            return;
        }
        hw.update_adaptive(collisions, packets);
        // Have the receive ring looked at, in case an interrupt was lost.
        self.regs.write(
            reg::ICS,
            if self.mode == IntMode::MsiX {
                icr::RXQ0
            } else {
                icr::RXDMT0
            },
        );
        self.flush_descriptors();
        if self.tx_hangs(hw) {
            kernel::dev_err!(
                &*self.dev,
                "{}: Detected Hardware Unit Hang\n",
                netdev.name()
            );
            self.reinit(hw);
            return;
        }
        if hw.laa_is_present {
            // The other port's reset may have undone it.
            let addr = hw.addr;
            hw.rar_set(0, &addr);
        }
        if self.has(flag::CHECK_PHY_HANG) {
            // Twice in a row, to be sure.
            let hung = hw.phy_looks_hung();
            let mut watch = self.watch.lock();
            watch.phy_hang_count = if hung { watch.phy_hang_count + 1 } else { 0 };
            if watch.phy_hang_count > 1 {
                watch.phy_hang_count = 0;
                drop(watch);
                kernel::pr_debug!("e1000e: PHY appears hung - resetting\n");
                self.reinit(hw);
                return;
            }
        }
        let up = self.up.lock();
        if *up {
            self.watchdog.schedule_after(WATCHDOG_PERIOD);
        }
    }

    /// Whether the oldest frame waits for longer than the link can explain,
    /// for the second time (`e1000_clean_tx_irq` and
    /// `e1000_print_hw_hang`).
    fn tx_hangs(&self, hw: &Hw) -> bool {
        self.clean_tx();
        let oldest = self.tx.lock().as_ref().and_then(TxRing::oldest);
        let late = oldest.is_some_and(|queued| {
            self.now().saturating_sub(queued) > self.tx_timeout.load(Ordering::Relaxed)
        }) && hw.read(reg::STATUS) & status::TXOFF == 0;
        let mut watch = self.watch.lock();
        let hung = late && watch.tx_hung;
        watch.tx_hung = late && !hung;
        hung
    }

    /// The link came up: set the transmitter up for its speed.
    fn link_up(&self, hw: &mut Hw, netdev: &NetDevice) {
        let link = hw.link();
        // e1000_print_link_info.
        let control = hw.read(reg::CTRL);
        kernel::dev_info!(
            &*self.dev,
            "{}: NIC Link is Up {} Mbps {} Duplex, Flow Control: {}\n",
            netdev.name(),
            link.speed,
            if link.full_duplex { "Full" } else { "Half" },
            match (control & ctrl::RFCE != 0, control & ctrl::TFCE != 0) {
                (true, true) => "Rx/Tx",
                (true, false) => "Rx",
                (false, true) => "Tx",
                (false, false) => "None",
            }
        );
        hw.check_downshift();
        if hw.phy.speed_downgraded {
            kernel::dev_warn!(
                &*self.dev,
                "{}: Link Speed was downgraded by SmartSpeed\n",
                netdev.name()
            );
        }
        let gigabit = link.speed == 1000;
        self.gigabit.store(gigabit, Ordering::Release);
        self.tx_timeout.store(
            match link.speed {
                10 => 16_000,
                100 => 10_000,
                _ => 1000,
            },
            Ordering::Relaxed,
        );
        if self.has(flag::TARC_SPEED_MODE_BIT) && !gigabit {
            hw.update(reg::tarc(0), |tarc| tarc & !TARC_SPEED_MODE);
        }
        // After TARC.
        hw.update(reg::TCTL, |tctl| tctl | tctl::EN);
        netdev.wake_queue();
        netdev.carrier_on();
    }

    /// The driver goes, or the machine: the card is quiet afterwards, and
    /// the firmware may have it.
    pub fn release(&self) {
        let hw = self.hw.lock();
        self.irq_disable();
        hw.set_hw_control(false);
    }
}

/// The interface's operations. The adapter holds the interface, so the
/// interface cannot hold the adapter itself.
pub struct Ops(pub Arc<Adapter>);

impl NetDeviceOps for Ops {
    const LIVE_ADDR_CHANGE: bool = true;

    /// `e1000_xmit_frame`.
    fn start_xmit(&self, frame: &[u8]) -> NetdevTx {
        let adapter = &self.0;
        let netdev = adapter.netdev();
        let mut ring = adapter.tx.lock();
        let Some(tx) = &mut *ring else {
            return NetdevTx::Ok;
        };
        let command = desc::TXD_CMD_EOP | desc::TXD_CMD_IDE | desc::TXD_CMD_RS;
        let taken = tx.queue(&adapter.regs, frame, command, adapter.now());
        // Under the ring's lock, or a cleaning in between would be missed.
        if tx.unused() < TX_STOP_THRESHOLD
            && let Some(netdev) = &netdev
        {
            netdev.stop_queue();
        }
        if taken { NetdevTx::Ok } else { NetdevTx::Busy }
    }

    /// `e1000e_open`.
    fn open(&self) -> Result {
        let adapter = &self.0;
        let mut hw = adapter.hw.lock();
        let hw = &mut *hw;
        if hw.read(reg::STATUS) == !0 {
            // It is gone, or its registers are.
            return Err(EIO);
        }
        if let Some(netdev) = adapter.netdev() {
            netdev.carrier_off();
            netdev.stop_queue();
        }
        let tx = TxRing::new(&adapter.dma, reg::TDT)?;
        let rx = RxRing::new(&adapter.dma, reg::RDT)?;
        *adapter.tx.lock() = Some(tx);
        *adapter.rx.lock() = Some(rx);
        if hw.has(flag::HAS_AMT) {
            hw.set_hw_control(true);
            adapter.reset(hw, true);
        }
        hw.power_up_phy();
        if hw.setup_link().is_err() {
            kernel::dev_warn!(&*adapter.dev, "the link was not set up\n");
        }
        *adapter.watch.lock() = Watch::default();
        adapter.start(hw);
        Ok(())
    }

    /// `e1000e_close`.
    fn stop(&self) {
        let adapter = &self.0;
        let mut hw = adapter.hw.lock();
        adapter.down(&mut hw, false);
        if let Some(netdev) = adapter.netdev() {
            kernel::dev_info!(&*adapter.dev, "{}: NIC Link is Down\n", netdev.name());
        }
        *adapter.tx.lock() = None;
        *adapter.rx.lock() = None;
        // The stack leaves its groups while the interface is down, and says
        // what it wants when it is up again.
        *adapter.rx_mode.lock() = RxMode::default();
        if hw.has(flag::HAS_AMT) {
            hw.set_hw_control(false);
        }
    }

    fn set_rx_mode(&self, mode: &RxMode) {
        *self.0.rx_mode.lock() = mode.clone();
        let hw = self.0.hw.lock();
        self.0.apply_rx_mode(&hw);
    }

    /// `e1000_set_mac`.
    fn set_mac_address(&self, addr: &[u8; ETH_ALEN]) -> Result {
        let mut hw = self.0.hw.lock();
        hw.addr = *addr;
        hw.rar_set(0, addr);
        if hw.has(flag::RESET_OVERWRITES_LAA) {
            hw.set_laa_state(true);
        }
        Ok(())
    }

    /// `e1000_vlan_rx_add_vid`.
    fn vlan_rx_add_vid(&self, _proto: u16, vid: u16) -> Result {
        self.set_vlan(vid, true);
        Ok(())
    }

    /// `e1000_vlan_rx_kill_vid`.
    fn vlan_rx_kill_vid(&self, _proto: u16, vid: u16) -> Result {
        self.set_vlan(vid, false);
        Ok(())
    }
}

impl Ops {
    fn set_vlan(&self, vid: u16, on: bool) {
        let hw = self.0.hw.lock();
        let register = usize::from(vid >> 5) & (VLAN_FILTER_TBL_SIZE - 1);
        let bit = 1u32 << (vid & 0x1f);
        let mut vlans = self.0.vlans.lock();
        if on {
            vlans[register] |= bit;
        } else {
            vlans[register] &= !bit;
        }
        hw.write(reg::VFTA + 4 * register, vlans[register]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttling_follows_the_traffic() {
        use Latency::{Bulk, Low};
        for (now, packets, bytes, next) in [
            (Low, 0, 0, Low),
            (Low, 5, 7500, Low),
            // Few and large, or large ones among many.
            (Low, 8, 12_000, Bulk),
            (Low, 20, 30_000, Bulk),
            (Low, 100, 50_000, Low),
            (Low, 2, 9000, Bulk),
            (Bulk, 40, 30_000, Low),
            (Bulk, 20, 30_000, Bulk),
            (Bulk, 4, 5000, Low),
        ] {
            assert_eq!(
                now.update(packets, bytes),
                next,
                "{now:?} {packets} {bytes}"
            );
        }
        assert_eq!(itr_register(20_000), 195);
        assert_eq!(itr_register(4000), 976);

        let mut throttle = Throttle {
            itr: 20_000,
            rx: Low,
            tx: Low,
            received: (0, 0),
            sent: (20, 30_000),
            pending: false,
        };
        assert_eq!(throttle.update(true), Some(4000));
        assert_eq!(throttle.update(true), None);
        // Back up in steps.
        throttle.sent = (4, 400);
        assert_eq!(throttle.update(true), Some(9000));
        assert_eq!(throttle.update(true), Some(14_000));
        assert_eq!(throttle.update(true), Some(19_000));
        assert_eq!(throttle.update(true), Some(20_000));
        // Slow links do not need more.
        assert_eq!(throttle.update(false), Some(4000));
    }
}
