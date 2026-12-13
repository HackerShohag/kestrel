// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! CPU frequency scaling, with the API of Linux's `kernel::cpufreq`.
//!
//! Frequency tables: a driver lists the frequencies a policy's CPUs can
//! run at, in kHz ([`TableBuilder`], or an OPP table's
//! [`crate::opp::Table::cpufreq_table`]), and is later asked to switch
//! to an entry of it by index ([`TableIndex`]). Kestrel keeps tables as
//! vectors, so they need no pinning and a [`TableIndex`] is checked where
//! it is used; Linux's `unsafe` constructors (`Table::from_raw`,
//! `TableIndex::new`) are safe here.

use core::any::Any;
use core::fmt::Write;
use core::marker::PhantomData;
use core::ops::Deref;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use rust_alloc::boxed::Box;
use rust_alloc::format;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::alloc::flags::GFP_KERNEL;
use crate::clk::{Clk, Hertz};
use crate::cpu::CpuId;
use crate::cpumask::Cpumask;
use crate::device::{Bound, Device};
use crate::error::{EEXIST, EINVAL, EIO, ENODEV, EPROBE_DEFER, Error, Result};
use crate::str::CStr;
use crate::sync::Mutex;
use crate::sysfs::{self, Attribute};
use crate::types::ForeignOwnable;

/// The transition latency a driver that knows none reports, in
/// nanoseconds (`CPUFREQ_DEFAULT_TRANSITION_LATENCY_NS`).
pub const DEFAULT_TRANSITION_LATENCY_NS: u32 = 1_000_000;

/// Flags of a table entry.
pub const BOOST_FREQ: u32 = 1 << 0;
/// An entry slower and costlier than another (`CPUFREQ_INEFFICIENT_FREQ`).
pub const INEFFICIENT_FREQ: u32 = 1 << 1;
/// The frequency of an entry to skip (`CPUFREQ_ENTRY_INVALID`).
pub const ENTRY_INVALID: u32 = !0;
/// The frequency of the entry that ends a table (`CPUFREQ_TABLE_END`).
pub const TABLE_END: u32 = !1;

/// Driver flags (`CPUFREQ_*`).
pub mod flags {
    /// The driver's `target` is called even when the frequency is
    /// unchanged, when the limits change.
    pub const NEED_UPDATE_LIMITS: u16 = 1 << 0;
    /// `loops_per_jiffy` does not change with the frequency.
    pub const CONST_LOOPS: u16 = 1 << 1;
    /// Register the policy as a cooling device for the thermal core.
    pub const IS_COOLING_DEV: u16 = 1 << 2;
    /// Each policy has its own governor tunables.
    pub const HAVE_GOVERNOR_PER_POLICY: u16 = 1 << 3;
    /// The driver reports finished transitions itself.
    pub const ASYNC_NOTIFICATION: u16 = 1 << 4;
    /// Check at start that the CPU runs at a frequency of the table.
    pub const NEED_INITIAL_FREQ_CHECK: u16 = 1 << 5;
    /// Do not pick a governor that switches frequencies by itself.
    pub const NO_AUTO_DYNAMIC_SWITCHING: u16 = 1 << 6;
}

/// How a target frequency maps to a table entry, each optionally limited
/// to efficient entries (`CPUFREQ_RELATION_*`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Relation {
    /// Select the lowest frequency at or above target.
    Low(bool),
    /// Select the highest frequency below or at target.
    High(bool),
    /// Select the closest frequency to the target.
    Close(bool),
}

/// An index into a [`Table`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct TableIndex(usize);

impl TableIndex {
    /// Index `index`; whether the table has it is checked where it is used.
    pub fn new(index: usize) -> Self {
        TableIndex(index)
    }
}

impl From<TableIndex> for usize {
    fn from(index: TableIndex) -> Self {
        index.0
    }
}

/// An entry of a frequency table (`struct cpufreq_frequency_table`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) flags: u32,
    pub(crate) driver_data: u32,
    /// In kHz, or [`ENTRY_INVALID`] or [`TABLE_END`].
    pub(crate) frequency: u32,
}

/// A frequency table, ended by an entry with [`TABLE_END`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    entries: Vec<Entry>,
}

impl Table {
    fn entry(&self, index: TableIndex) -> Result<&Entry> {
        self.entries
            .get(index.0)
            .filter(|entry| entry.frequency != TABLE_END)
            .ok_or(EINVAL)
    }

    /// The frequency at `index`.
    pub fn freq(&self, index: TableIndex) -> Result<Hertz> {
        Ok(Hertz::from_khz(self.entry(index)?.frequency.into()))
    }

    /// The flags at `index` (0 if there is no such entry).
    pub fn flags(&self, index: TableIndex) -> u32 {
        self.entry(index).map_or(0, |entry| entry.flags)
    }

    /// The driver's data at `index` (0 if there is no such entry).
    pub fn data(&self, index: TableIndex) -> u32 {
        self.entry(index).map_or(0, |entry| entry.driver_data)
    }

    /// The entries before the end, invalid ones included
    /// (`cpufreq_for_each_entry_idx`).
    pub(crate) fn entries(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries
            .iter()
            .take_while(|entry| entry.frequency != TABLE_END)
            .enumerate()
    }

    /// The valid entries (`cpufreq_for_each_valid_entry_idx`).
    pub(crate) fn valid(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries()
            .filter(|(_, entry)| entry.frequency != ENTRY_INVALID)
    }
}

/// A table a driver built.
pub struct TableBox {
    table: Table,
}

impl TableBox {
    fn new(entries: Vec<Entry>) -> Result<Self> {
        if entries.is_empty() {
            return Err(EINVAL);
        }
        Ok(TableBox {
            table: Table { entries },
        })
    }
}

impl Deref for TableBox {
    type Target = Table;

    fn deref(&self) -> &Table {
        &self.table
    }
}

/// Builds a [`TableBox`] entry by entry.
#[derive(Default)]
pub struct TableBuilder {
    entries: Vec<Entry>,
}

impl TableBuilder {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, frequency: u32, flags: u32, driver_data: u32) -> Result {
        self.entries.push(Entry {
            flags,
            driver_data,
            frequency,
        });
        Ok(())
    }

    /// Add an entry for `freq`.
    pub fn add(&mut self, freq: Hertz, flags: u32, driver_data: u32) -> Result {
        self.push(freq.as_khz() as u32, flags, driver_data)
    }

    /// Add an entry that is skipped ([`ENTRY_INVALID`]), as drivers do for
    /// a duplicate frequency to keep their indices.
    pub fn add_invalid(&mut self, flags: u32, driver_data: u32) -> Result {
        self.push(ENTRY_INVALID, flags, driver_data)
    }

    /// End the table.
    pub fn to_table(mut self) -> Result<TableBox> {
        self.push(TABLE_END, 0, 0)?;
        TableBox::new(self.entries)
    }
}

/// The limits a driver's `verify` checks and may narrow
/// (`struct cpufreq_policy_data`).
pub struct PolicyData {
    cpu: CpuId,
    /// kHz.
    min: u32,
    max: u32,
    cpuinfo_min: u32,
    cpuinfo_max: u32,
    freq_table: Option<Table>,
}

impl PolicyData {
    /// The policy's first CPU.
    pub fn cpu(&self) -> CpuId {
        self.cpu
    }

    /// The lowest frequency asked for.
    pub fn min(&self) -> Hertz {
        Hertz::from_khz(self.min.into())
    }

    /// The highest frequency asked for.
    pub fn max(&self) -> Hertz {
        Hertz::from_khz(self.max.into())
    }

    /// `cpufreq_verify_within_cpu_limits`.
    fn within_cpu_limits(&mut self) {
        self.max = self.max.clamp(self.cpuinfo_min, self.cpuinfo_max);
        self.min = self.min.clamp(self.cpuinfo_min, self.max);
    }

    /// Keep the limits inside what the CPUs can do and around at least one
    /// frequency of the table (`cpufreq_generic_frequency_table_verify`).
    pub fn generic_verify(&mut self) -> Result {
        if self.freq_table.is_none() {
            return Err(ENODEV);
        }
        self.within_cpu_limits();
        let table = self.freq_table.as_ref().ok_or(ENODEV)?;
        let mut next_larger = u32::MAX;
        let mut found = false;
        for (_, entry) in table.valid() {
            let freq = entry.frequency;
            if freq >= self.min && freq <= self.max {
                found = true;
                break;
            }
            if freq > self.max && freq < next_larger {
                next_larger = freq;
            }
        }
        if !found {
            self.max = next_larger;
            self.within_cpu_limits();
        }
        Ok(())
    }
}

/// The governors (`scaling_governor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Governor {
    /// The highest frequency allowed.
    Performance,
    /// The lowest frequency allowed.
    Powersave,
    /// What `scaling_setspeed` says.
    Userspace,
    /// As fast as the CPUs' load needs.
    Schedutil,
}

const GOVERNORS: [Governor; 4] = [
    Governor::Performance,
    Governor::Powersave,
    Governor::Userspace,
    Governor::Schedutil,
];

impl Governor {
    fn name(self) -> &'static str {
        match self {
            Governor::Performance => "performance",
            Governor::Powersave => "powersave",
            Governor::Userspace => "userspace",
            Governor::Schedutil => "schedutil",
        }
    }

    /// Whether it changes the frequency by itself.
    fn dynamic(self) -> bool {
        self == Governor::Schedutil
    }
}

/// What schedutil remembers between samples (`struct sugov_policy`).
#[derive(Default)]
struct Sugov {
    /// When it last sampled, and each CPU's idle time then.
    last: Option<(Duration, Vec<(CpuId, Duration)>)>,
}

/// A policy: the CPUs that switch frequency together, and how
/// (`struct cpufreq_policy`). Drivers get it in their callbacks.
pub struct Policy {
    cpu: CpuId,
    cpus: Cpumask,
    related_cpus: Cpumask,
    /// kHz.
    min: u32,
    max: u32,
    cur: u32,
    suspend_freq: u32,
    cpuinfo_min: u32,
    cpuinfo_max: u32,
    transition_latency_ns: u32,
    transition_delay_us: u32,
    dvfs_possible_from_any_cpu: bool,
    fast_switch_possible: bool,
    freq_table: Option<Table>,
    /// The index of the entry last resolved (`cached_resolved_idx`).
    cached_resolved_idx: Option<usize>,
    clk: Option<Arc<Clk>>,
    driver_data: Option<Box<dyn Any + Send + Sync>>,
    ops: &'static Ops,
    governor: Governor,
    /// The frequency `scaling_setspeed` asked for (userspace).
    setspeed: u32,
    /// The limits user space set (`scaling_min_freq`, `scaling_max_freq`).
    user_min: u32,
    user_max: u32,
    /// The highest frequency cooling allows.
    cooling_max: u32,
    sugov: Sugov,
}

impl Policy {
    fn new(cpu: CpuId, ops: &'static Ops) -> Policy {
        let mut cpus = Cpumask::default();
        cpus.set(cpu);
        Policy {
            cpu,
            cpus,
            related_cpus: cpus,
            min: 0,
            max: 0,
            cur: 0,
            suspend_freq: 0,
            cpuinfo_min: 0,
            cpuinfo_max: 0,
            transition_latency_ns: 0,
            transition_delay_us: 0,
            dvfs_possible_from_any_cpu: false,
            fast_switch_possible: false,
            freq_table: None,
            cached_resolved_idx: None,
            clk: None,
            driver_data: None,
            ops,
            governor: Governor::Performance,
            setspeed: 0,
            user_min: 0,
            user_max: u32::MAX,
            cooling_max: u32::MAX,
            sugov: Sugov::default(),
        }
    }

    /// The policy's first CPU.
    pub fn cpu(&self) -> CpuId {
        self.cpu
    }

    /// The lowest frequency allowed now.
    pub fn min(&self) -> Hertz {
        Hertz::from_khz(self.min.into())
    }

    /// Set the lowest frequency allowed.
    pub fn set_min(&mut self, min: Hertz) -> &mut Self {
        self.min = min.as_khz() as u32;
        self
    }

    /// The highest frequency allowed now.
    pub fn max(&self) -> Hertz {
        Hertz::from_khz(self.max.into())
    }

    /// Set the highest frequency allowed.
    pub fn set_max(&mut self, max: Hertz) -> &mut Self {
        self.max = max.as_khz() as u32;
        self
    }

    /// The frequency the CPUs run at, as last set or read.
    pub fn cur(&self) -> Hertz {
        Hertz::from_khz(self.cur.into())
    }

    /// The frequency to run at while the system sleeps.
    pub fn suspend_freq(&self) -> Hertz {
        Hertz::from_khz(self.suspend_freq.into())
    }

    /// Set the frequency to run at while the system sleeps.
    pub fn set_suspend_freq(&mut self, freq: Hertz) -> &mut Self {
        self.suspend_freq = freq.as_khz() as u32;
        self
    }

    /// Switch to the suspend frequency (`cpufreq_generic_suspend`).
    pub fn generic_suspend(&mut self) -> Result {
        if self.suspend_freq == 0 {
            return Ok(());
        }
        driver_target(self, self.suspend_freq, Relation::High(false))
    }

    /// The policy clock's rate in kHz (`cpufreq_generic_get`), 0 without
    /// one.
    pub fn generic_get(&self) -> Result<u32> {
        Ok(self
            .clk
            .as_ref()
            .map_or(0, |clk| (clk.rate().as_hz() / 1000) as u32))
    }

    /// Register the energy model from the OPPs: Kestrel has none.
    pub fn register_em_opp(&mut self) {}

    /// The policy's CPUs, which `init` may add to.
    pub fn cpus(&mut self) -> &mut Cpumask {
        &mut self.cpus
    }

    /// The CPUs the policy was made for, online or not.
    pub fn related_cpus(&self) -> &Cpumask {
        &self.related_cpus
    }

    /// The clock of `dev` called `name`, whose rate is the policy's
    /// frequency: the core keeps a handle of its own, so this is safe
    /// here.
    pub fn set_clk(&mut self, dev: &Device, name: Option<&CStr>) -> Result<Clk> {
        let clk = Clk::get(dev, name)?;
        self.clk = Some(Arc::new(Clk::get(dev, name)?));
        Ok(clk)
    }

    /// Whether any CPU may switch the policy's frequency.
    pub fn set_dvfs_possible_from_any_cpu(&mut self, val: bool) -> &mut Self {
        self.dvfs_possible_from_any_cpu = val;
        self
    }

    /// Whether the driver can switch without sleeping (`fast_switch`).
    pub fn fast_switch_possible(&self) -> bool {
        self.fast_switch_possible
    }

    /// Say whether the driver can switch without sleeping.
    pub fn set_fast_switch_possible(&mut self, val: bool) -> &mut Self {
        self.fast_switch_possible = val;
        self
    }

    /// How long a switch takes, in nanoseconds.
    pub fn set_transition_latency_ns(&mut self, latency_ns: u32) -> &mut Self {
        self.transition_latency_ns = latency_ns;
        self
    }

    /// The lowest frequency the CPUs can run at.
    pub fn set_cpuinfo_min_freq(&mut self, min_freq: Hertz) -> &mut Self {
        self.cpuinfo_min = min_freq.as_khz() as u32;
        self
    }

    /// The highest frequency the CPUs can run at.
    pub fn set_cpuinfo_max_freq(&mut self, max_freq: Hertz) -> &mut Self {
        self.cpuinfo_max = max_freq.as_khz() as u32;
        self
    }

    /// The least time between two switches, in microseconds.
    pub fn set_transition_delay_us(&mut self, transition_delay_us: u32) -> &mut Self {
        self.transition_delay_us = transition_delay_us;
        self
    }

    /// The policy's frequency table. `EINVAL` without one.
    pub fn freq_table(&self) -> Result<&Table> {
        self.freq_table.as_ref().ok_or(EINVAL)
    }

    /// Give the policy its frequency table. The core keeps a copy, so this
    /// is safe here.
    pub fn set_freq_table(&mut self, table: &Table) -> &mut Self {
        self.freq_table = Some(table.clone());
        self
    }

    /// The data the driver's `init` returned.
    pub fn data<T: ForeignOwnable>(&mut self) -> Option<T::Borrowed<'_>> {
        let data = self.driver_data.as_ref()?.downcast_ref::<T>()?;
        Some(T::borrow(data))
    }

    /// The index of the table entry last resolved for a switch.
    pub fn cached_resolved_idx(&self) -> Option<TableIndex> {
        self.cached_resolved_idx.map(TableIndex)
    }

    fn data_for_verify(&self) -> PolicyData {
        PolicyData {
            cpu: self.cpu,
            min: self.user_min,
            max: self.user_max.min(self.cooling_max),
            cpuinfo_min: self.cpuinfo_min,
            cpuinfo_max: self.cpuinfo_max,
            freq_table: self.freq_table.clone(),
        }
    }
}

/// A cpufreq driver (`struct cpufreq_driver`).
#[macros::vtable]
pub trait Driver {
    /// Driver's name.
    const NAME: &'static CStr;
    /// Driver's flags ([`flags`]).
    const FLAGS: u16;
    /// Whether boost frequencies are on to start with.
    const BOOST_ENABLED: bool;
    /// What `init` gives the policy.
    type PData: ForeignOwnable;

    /// Set up a policy for `policy.cpu()` and the CPUs that share it.
    fn init(policy: &mut Policy) -> Result<Self::PData>;
    /// Undo `init`.
    fn exit(_policy: &mut Policy, _data: Option<Self::PData>) -> Result {
        Err(EINVAL)
    }
    /// A CPU of the policy came online again.
    fn online(_policy: &mut Policy) -> Result {
        Err(EINVAL)
    }
    /// A CPU of the policy goes offline.
    fn offline(_policy: &mut Policy) -> Result {
        Err(EINVAL)
    }
    /// The system goes to sleep.
    fn suspend(_policy: &mut Policy) -> Result {
        Err(EINVAL)
    }
    /// The system woke.
    fn resume(_policy: &mut Policy) -> Result {
        Err(EINVAL)
    }
    /// The policy is ready.
    fn ready(_policy: &mut Policy) {}
    /// Check and narrow the limits.
    fn verify(data: &mut PolicyData) -> Result;
    /// Set the limits, for drivers that choose frequencies themselves.
    fn setpolicy(_policy: &mut Policy) -> Result {
        Err(EINVAL)
    }
    /// Switch to `target_freq` (kHz) by `relation`.
    fn target(_policy: &mut Policy, _target_freq: u32, _relation: Relation) -> Result {
        Err(EINVAL)
    }
    /// Switch to table entry `index`.
    fn target_index(_policy: &mut Policy, _index: TableIndex) -> Result {
        Err(EINVAL)
    }
    /// Switch to `target_freq` (kHz) without sleeping; the frequency set,
    /// or 0.
    fn fast_switch(_policy: &mut Policy, _target_freq: u32) -> u32 {
        0
    }
    /// Set performance levels directly.
    fn adjust_perf(_policy: &mut Policy, _min_perf: usize, _target_perf: usize, _capacity: usize) {}
    /// A frequency to pass through on the way to entry `index` (kHz), or 0.
    fn get_intermediate(_policy: &mut Policy, _index: TableIndex) -> u32 {
        0
    }
    /// Switch to the intermediate frequency.
    fn target_intermediate(_policy: &mut Policy, _index: TableIndex) -> Result {
        Err(EINVAL)
    }
    /// The frequency the CPUs run at, in kHz.
    fn get(_policy: &mut Policy) -> Result<u32> {
        Err(EINVAL)
    }
    /// The firmware's limits changed.
    fn update_limits(_policy: &mut Policy) {}
    /// The firmware's highest frequency, in kHz.
    fn bios_limit(_policy: &mut Policy) -> Result<u32> {
        Err(EINVAL)
    }
    /// Turn boost frequencies on or off.
    fn set_boost(_policy: &mut Policy, _state: i32) -> Result {
        Err(EINVAL)
    }
    /// Register the policy's energy model.
    fn register_em(_policy: &mut Policy) {}
}

type AnyData = Box<dyn Any + Send + Sync>;

/// A driver's callbacks, without its type (the C `cpufreq_driver`).
pub(crate) struct Ops {
    name: &'static CStr,
    flags: u16,
    boost_enabled: bool,
    init: fn(&mut Policy) -> Result<AnyData>,
    exit: Option<fn(&mut Policy, Option<AnyData>) -> Result>,
    ready: fn(&mut Policy),
    verify: fn(&mut PolicyData) -> Result,
    setpolicy: Option<fn(&mut Policy) -> Result>,
    target: Option<fn(&mut Policy, u32, Relation) -> Result>,
    target_index: Option<fn(&mut Policy, TableIndex) -> Result>,
    fast_switch: Option<fn(&mut Policy, u32) -> u32>,
    get_intermediate: Option<fn(&mut Policy, TableIndex) -> u32>,
    target_intermediate: Option<fn(&mut Policy, TableIndex) -> Result>,
    get: Option<fn(&mut Policy) -> Result<u32>>,
    register_em: fn(&mut Policy),
}

fn init_erased<T: Driver>(policy: &mut Policy) -> Result<AnyData> {
    T::init(policy).map(|data| Box::new(data) as AnyData)
}

fn exit_erased<T: Driver>(policy: &mut Policy, data: Option<AnyData>) -> Result {
    let data = data
        .and_then(|data| data.downcast::<T::PData>().ok())
        .map(|data| *data);
    T::exit(policy, data)
}

/// A registered cpufreq driver; dropping it tears its policies down.
pub struct Registration<T: Driver> {
    _driver: PhantomData<fn() -> T>,
}

impl<T: Driver> Registration<T> {
    const OPS: Ops = Ops {
        name: T::NAME,
        flags: T::FLAGS,
        boost_enabled: T::BOOST_ENABLED,
        init: init_erased::<T>,
        exit: if T::HAS_EXIT {
            Some(exit_erased::<T>)
        } else {
            None
        },
        ready: T::ready,
        verify: T::verify,
        setpolicy: if T::HAS_SETPOLICY {
            Some(T::setpolicy)
        } else {
            None
        },
        target: if T::HAS_TARGET { Some(T::target) } else { None },
        target_index: if T::HAS_TARGET_INDEX {
            Some(T::target_index)
        } else {
            None
        },
        fast_switch: if T::HAS_FAST_SWITCH {
            Some(T::fast_switch)
        } else {
            None
        },
        get_intermediate: if T::HAS_GET_INTERMEDIATE {
            Some(T::get_intermediate)
        } else {
            None
        },
        target_intermediate: if T::HAS_TARGET_INTERMEDIATE {
            Some(T::target_intermediate)
        } else {
            None
        },
        get: if T::HAS_GET { Some(T::get) } else { None },
        register_em: T::register_em,
    };

    /// Register the driver (`cpufreq_register_driver`): a policy for each
    /// CPU it sets one up for. `EEXIST` while another driver is
    /// registered, `ENODEV` if it set up none.
    pub fn new() -> Result<Self> {
        register(&Self::OPS)?;
        Ok(Registration {
            _driver: PhantomData,
        })
    }

    /// Register the driver for as long as `dev` stays bound.
    pub fn new_foreign_owned(dev: &Device<Bound>) -> Result {
        register(&Self::OPS)?;
        crate::devres::register::<_, Error>(dev, Unregister(&Self::OPS), GFP_KERNEL)
    }
}

impl<T: Driver> Drop for Registration<T> {
    fn drop(&mut self) {
        unregister(&Self::OPS);
    }
}

/// What a device keeps for a driver registered with
/// [`Registration::new_foreign_owned`].
struct Unregister(&'static Ops);

impl Drop for Unregister {
    fn drop(&mut self) {
        unregister(self.0);
    }
}

/// A policy the core holds.
struct Shared {
    /// `policyN`: its first CPU's number.
    id: u32,
    policy: Mutex<Policy>,
    /// The policy's cooling device, if the driver asked for one.
    cdev: SpinLock<Option<crate::thermal::CoolingDevice>>,
}

/// The registered driver and its policies.
static DRIVER: SpinLock<Option<&'static Ops>> = SpinLock::new(None);
static POLICIES: SpinLock<Vec<Arc<Shared>>> = SpinLock::new(Vec::new());

fn policies() -> Vec<Arc<Shared>> {
    POLICIES.lock().clone()
}

/// The policy CPU `cpu` belongs to.
fn shared_of(cpu: CpuId) -> Option<Arc<Shared>> {
    policies()
        .into_iter()
        .find(|shared| shared.policy.lock().related_cpus.test(cpu))
}

/// `cpufreq_frequency_table_target`, for any table
/// (`cpufreq_table_index_unsorted`): the entry within the limits that
/// `relation` picks for `target` (kHz).
fn table_target(policy: &Policy, table: &Table, target: u32, relation: Relation) -> Option<usize> {
    let mut optimal: Option<(u32, usize)> = None;
    let mut suboptimal: Option<(u32, usize)> = None;
    for (index, entry) in table.valid() {
        let freq = entry.frequency;
        if freq < policy.min || freq > policy.max {
            continue;
        }
        if freq == target {
            return Some(index);
        }
        let (above, below) = (freq > target, freq < target);
        match relation {
            Relation::High(_) if below => {
                if optimal.is_none_or(|(best, _)| freq >= best) {
                    optimal = Some((freq, index));
                }
            }
            Relation::High(_) => {
                if suboptimal.is_none_or(|(best, _)| freq <= best) {
                    suboptimal = Some((freq, index));
                }
            }
            Relation::Low(_) if above => {
                if optimal.is_none_or(|(best, _)| freq <= best) {
                    optimal = Some((freq, index));
                }
            }
            Relation::Low(_) => {
                if suboptimal.is_none_or(|(best, _)| freq >= best) {
                    suboptimal = Some((freq, index));
                }
            }
            Relation::Close(_) => {
                let diff = freq.abs_diff(target);
                if optimal.is_none_or(|(best, _)| diff < best || (diff == best && above)) {
                    optimal = Some((diff, index));
                }
            }
        }
    }
    optimal.or(suboptimal).map(|(_, index)| index)
}

/// `__resolve_freq`: `target` within the limits and, with a table, the
/// entry for it.
fn resolve_freq(policy: &mut Policy, target: u32, relation: Relation) -> u32 {
    let target = target.clamp(policy.min, policy.max.max(policy.min));
    let Some(table) = policy.freq_table.as_ref() else {
        return target;
    };
    match table_target(policy, table, target, relation) {
        Some(index) => {
            let freq = table.entries[index].frequency;
            policy.cached_resolved_idx = Some(index);
            freq
        }
        None => target,
    }
}

/// `__cpufreq_driver_target`: switch the policy's CPUs to the frequency
/// `relation` picks for `target` (kHz).
fn driver_target(policy: &mut Policy, target: u32, relation: Relation) -> Result {
    let ops = policy.ops;
    let target = resolve_freq(policy, target, relation);
    if target == policy.cur && ops.flags & flags::NEED_UPDATE_LIMITS == 0 {
        return Ok(());
    }
    if let Some(driver_target) = ops.target {
        driver_target(policy, target, relation)?;
        policy.cur = target;
        return Ok(());
    }
    let Some(target_index) = ops.target_index else {
        return Err(EINVAL);
    };
    let index = TableIndex(policy.cached_resolved_idx.ok_or(EINVAL)?);
    if let (Some(get_intermediate), Some(target_intermediate)) =
        (ops.get_intermediate, ops.target_intermediate)
    {
        let intermediate = get_intermediate(policy, index);
        if intermediate != 0 {
            target_intermediate(policy, index)?;
            policy.cur = intermediate;
        }
    }
    target_index(policy, index)?;
    policy.cur = policy.freq_table()?.freq(index)?.as_khz() as u32;
    Ok(())
}

/// `cpufreq_set_policy`: apply the user's and the cooling limits, as the
/// driver narrows them, and let the governor follow.
fn set_limits(policy: &mut Policy) -> Result {
    let mut data = policy.data_for_verify();
    data.within_cpu_limits();
    (policy.ops.verify)(&mut data)?;
    policy.min = data.min;
    policy.max = data.max;
    if let Some(setpolicy) = policy.ops.setpolicy {
        return setpolicy(policy);
    }
    governor_limits(policy)
}

/// `cpufreq_gov_*_limits`: where the governor goes when the limits move.
fn governor_limits(policy: &mut Policy) -> Result {
    match policy.governor {
        Governor::Performance => driver_target(policy, policy.max, Relation::High(false)),
        Governor::Powersave => driver_target(policy, policy.min, Relation::Low(false)),
        Governor::Userspace => {
            let speed = if policy.setspeed == 0 {
                policy.cur
            } else {
                policy.setspeed
            };
            driver_target(policy, speed, Relation::Low(false))
        }
        Governor::Schedutil => {
            if policy.cur > policy.max {
                driver_target(policy, policy.max, Relation::High(false))
            } else if policy.cur < policy.min {
                driver_target(policy, policy.min, Relation::Low(false))
            } else {
                Ok(())
            }
        }
    }
}

/// `cpufreq_policy_transition_delay_us`: how often schedutil may switch.
fn transition_delay_us(policy: &Policy) -> u32 {
    if policy.transition_delay_us != 0 {
        return policy.transition_delay_us;
    }
    let latency = policy.transition_latency_ns / 1000;
    if latency == 0 {
        return LATENCY_MULTIPLIER;
    }
    let max_delay_us = 2000;
    if latency > max_delay_us {
        latency
    } else {
        (latency * LATENCY_MULTIPLIER).min(max_delay_us)
    }
}

const LATENCY_MULTIPLIER: u32 = 1000;

/// The shortest time between schedutil's samples. Linux's schedutil runs
/// on the scheduler's updates; Kestrel's samples each CPU's idle time,
/// and less often than a fast driver could switch, so that sampling
/// stays cheap.
const SCHEDUTIL_MIN_PERIOD: Duration = Duration::from_millis(10);

fn schedutil_period(policy: &Policy) -> Duration {
    Duration::from_micros(transition_delay_us(policy).into()).max(SCHEDUTIL_MIN_PERIOD)
}

/// One schedutil step (`sugov_update_shared` with `get_next_freq`): the
/// busiest CPU's share of the time since the last sample, at the current
/// frequency, asks for that much work at 80% load; the lowest table
/// frequency at or above that is chosen. `idle` gives a CPU's idle time.
fn schedutil_update(
    policy: &mut Policy,
    now: Duration,
    idle: &dyn Fn(CpuId) -> Option<Duration>,
) -> Result {
    let samples: Vec<(CpuId, Duration)> = policy
        .cpus
        .iter()
        .filter_map(|cpu| Some((cpu, idle(cpu)?)))
        .collect();
    let Some((then, previous)) = policy.sugov.last.replace((now, samples.clone())) else {
        return Ok(());
    };
    let wall = now.saturating_sub(then);
    if wall.is_zero() {
        return Ok(());
    }
    // Busy share of the busiest CPU, in thousandths.
    let util = samples
        .iter()
        .filter_map(|(cpu, idle_now)| {
            let (_, idle_then) = previous.iter().find(|(other, _)| other == cpu)?;
            let idle = idle_now.saturating_sub(*idle_then).min(wall);
            Some(((wall - idle).as_nanos() * 1000 / wall.as_nanos()) as u64)
        })
        .max()
        .unwrap_or(0);
    let reference = if policy.cur == 0 {
        policy.cpuinfo_max
    } else {
        policy.cur
    };
    let reference = u64::from(reference) + u64::from(reference >> 2);
    let next = (reference * util / 1000) as u32;
    let next = resolve_freq(policy, next, Relation::Low(false));
    if next == policy.cur {
        return Ok(());
    }
    if let (Some(fast_switch), true) = (policy.ops.fast_switch, policy.fast_switch_possible) {
        let set = fast_switch(policy, next);
        if set != 0 {
            policy.cur = set;
        }
        return Ok(());
    }
    driver_target(policy, next, Relation::Low(false))
}

/// The idle time of CPU `cpu` so far.
#[cfg_attr(not(target_os = "none"), allow(dead_code))]
fn cpu_idle_time(cpu: CpuId) -> Option<Duration> {
    #[cfg(target_os = "none")]
    return kestrel_core::cpu::idle_time(cpu.as_u32() as usize);
    #[cfg(not(target_os = "none"))]
    {
        let _ = cpu;
        None
    }
}

/// Run schedutil for the policies whose sample is due; how long until the
/// next one is. What the governor task runs; host tests call it with
/// their own idle times.
#[cfg_attr(not(any(target_os = "none", test)), allow(dead_code))]
fn run_schedutil(now: Duration, idle: &dyn Fn(CpuId) -> Option<Duration>) -> Option<Duration> {
    let mut next: Option<Duration> = None;
    for shared in policies() {
        let mut policy = shared.policy.lock();
        if policy.governor != Governor::Schedutil {
            continue;
        }
        let period = schedutil_period(&policy);
        let due = policy
            .sugov
            .last
            .as_ref()
            .map_or(now, |(then, _)| *then + period);
        if due <= now
            && let Err(error) = schedutil_update(&mut policy, now, idle)
        {
            crate::pr_warn!("cpufreq: policy{}: {error:?}\n", shared.id);
        }
        let wait = policy
            .sugov
            .last
            .as_ref()
            .map_or(period, |(then, _)| (*then + period).saturating_sub(now));
        next = Some(next.map_or(wait, |next| next.min(wait)));
    }
    next
}

mod governor_task {
    use super::*;

    static STARTED: AtomicBool = AtomicBool::new(false);
    static KICKED: AtomicBool = AtomicBool::new(false);

    #[cfg(target_os = "none")]
    static WAKE: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

    /// A policy switched to schedutil: make sure the task runs.
    pub(super) fn kick() {
        KICKED.store(true, Ordering::Release);
        #[cfg(target_os = "none")]
        {
            if !STARTED.swap(true, Ordering::AcqRel)
                && kestrel_sched::spawn("cpufreq", run).is_none()
            {
                STARTED.store(false, Ordering::Release);
            }
            WAKE.wake_all();
        }
        #[cfg(not(target_os = "none"))]
        let _ = &STARTED;
    }

    #[cfg(target_os = "none")]
    fn run() {
        loop {
            KICKED.store(false, Ordering::Release);
            let wait =
                run_schedutil(crate::time::now(), &cpu_idle_time).unwrap_or(Duration::from_secs(1));
            let wait = crate::time::Delta::from_nanos(wait.as_nanos() as i64);
            let _ = WAKE.wait_until_timeout(wait, || KICKED.load(Ordering::Acquire).then_some(()));
        }
    }
}

/// Start `governor` on the policy (`cpufreq_init_governor` and
/// `cpufreq_start_governor`).
fn start_governor(policy: &mut Policy, governor: Governor) -> Result {
    if governor.dynamic() && policy.ops.flags & flags::NO_AUTO_DYNAMIC_SWITCHING != 0 {
        return Err(EINVAL);
    }
    policy.governor = governor;
    policy.sugov = Sugov::default();
    if governor == Governor::Userspace {
        policy.setspeed = policy.cur;
    }
    if governor == Governor::Schedutil {
        governor_task::kick();
    }
    governor_limits(policy)
}

/// `cpufreq_online` for CPU `cpu`: a policy, if the driver sets one up.
fn online(ops: &'static Ops, cpu: CpuId) -> Result<Arc<Shared>> {
    let mut policy = Policy::new(cpu, ops);
    let data = (ops.init)(&mut policy)?;
    policy.driver_data = Some(data);
    policy.related_cpus = policy.cpus;
    // `cpufreq_table_validate_and_sort`: the CPUs' limits from the
    // table; boost frequencies count only while boost is on.
    if let Some(table) = policy.freq_table.as_ref() {
        let valid = table
            .valid()
            .filter(|(_, entry)| ops.boost_enabled || entry.flags & BOOST_FREQ == 0);
        let (min, max) = valid.fold((u32::MAX, 0), |(min, max), (_, entry)| {
            (min.min(entry.frequency), max.max(entry.frequency))
        });
        if max == 0 {
            return Err(EINVAL);
        }
        policy.cpuinfo_min = min;
        policy.cpuinfo_max = max;
    }
    policy.min = policy.cpuinfo_min;
    policy.max = policy.cpuinfo_max;
    if let Some(get) = ops.get {
        policy.cur = get(&mut policy)?;
        if policy.cur == 0 {
            return Err(EIO);
        }
    }
    let mut data = policy.data_for_verify();
    data.within_cpu_limits();
    (ops.verify)(&mut data)?;
    policy.min = data.min;
    policy.max = data.max;
    // Start from a frequency of the table.
    if ops.flags & flags::NEED_INITIAL_FREQ_CHECK != 0
        && ops.setpolicy.is_none()
        && let Some(table) = policy.freq_table.as_ref()
        && !table
            .valid()
            .any(|(_, entry)| entry.frequency == policy.cur)
    {
        let below = policy.cur.saturating_sub(1);
        if let Err(error) = driver_target(&mut policy, below, Relation::Low(false)) {
            crate::pr_warn!(
                "cpufreq: cpu{}: no table frequency: {error:?}\n",
                cpu.as_u32()
            );
        }
    }
    let governor = if ops.setpolicy.is_some() || ops.flags & flags::NO_AUTO_DYNAMIC_SWITCHING != 0 {
        Governor::Performance
    } else {
        Governor::Schedutil
    };
    if let Some(setpolicy) = ops.setpolicy {
        setpolicy(&mut policy)?;
    } else {
        start_governor(&mut policy, governor)?;
    }
    (ops.register_em)(&mut policy);
    (ops.ready)(&mut policy);
    Ok(Arc::new(Shared {
        id: cpu.as_u32(),
        policy: Mutex::__new(policy),
        cdev: SpinLock::new(None),
    }))
}

/// A policy as a cooling device (`cpufreq_cooling.c`): state `k` caps
/// the policy at its `k`-th highest table frequency, state 0 at the
/// highest. Like Linux it counts every valid entry, boost ones too.
struct Cooling {
    shared: Weak<Shared>,
    /// The table's valid frequencies, highest first, in kHz.
    freqs: Vec<u32>,
    state: AtomicU64,
}

impl crate::thermal::CoolingOps for Cooling {
    fn get_max_state(&self) -> Result<u64> {
        Ok(self.freqs.len() as u64 - 1)
    }

    fn get_cur_state(&self) -> Result<u64> {
        Ok(self.state.load(Ordering::Relaxed))
    }

    fn set_cur_state(&self, state: u64) -> Result {
        let index = usize::try_from(state).map_err(|_| EINVAL)?;
        let freq = *self.freqs.get(index).ok_or(EINVAL)?;
        if self.state.load(Ordering::Relaxed) == state {
            return Ok(());
        }
        let shared = self.shared.upgrade().ok_or(ENODEV)?;
        let mut policy = shared.policy.lock();
        policy.cooling_max = freq;
        // The cap holds even if the driver fails to switch now; the next
        // limits update tries again.
        self.state.store(state, Ordering::Relaxed);
        set_limits(&mut policy)
    }
}

/// `of_cpufreq_cooling_register`, for a driver with `IS_COOLING_DEV`: a
/// cooling device `cpufreq-cpuN` for the policy, if its CPU's node has
/// `#cooling-cells`. Called with no lock held: registering may cool the
/// policy at once, through [`Cooling::set_cur_state`].
fn register_cooling(shared: &Arc<Shared>) -> Option<crate::thermal::CoolingDevice> {
    let (cpu, freqs) = {
        let policy = shared.policy.lock();
        if policy.ops.flags & flags::IS_COOLING_DEV == 0 {
            return None;
        }
        let mut freqs: Vec<u32> = policy
            .freq_table
            .as_ref()?
            .valid()
            .map(|(_, entry)| entry.frequency)
            .collect();
        freqs.sort_unstable_by(|a, b| b.cmp(a));
        (policy.cpu, freqs)
    };
    if freqs.is_empty() {
        return None;
    }
    let dev = crate::cpu::from_cpu(cpu).ok()?;
    let node = dev.fwnode()?;
    if !node.property_present(c"#cooling-cells") {
        return None;
    }
    let name = format!("cpufreq-{}", dev.name().to_str().unwrap_or("cpu"));
    let ops = Arc::new(Cooling {
        shared: Arc::downgrade(shared),
        freqs,
        state: AtomicU64::new(0),
    });
    match crate::thermal::CoolingDevice::of_register(Some(node), &name, ops) {
        Ok(cdev) => Some(cdev),
        Err(error) => {
            crate::pr_err!("cpufreq: {name}: cooling device: {error:?}\n");
            None
        }
    }
}

/// Register the driver `ops`: a policy for each CPU not yet in one.
fn register(ops: &'static Ops) -> Result {
    {
        let mut driver = DRIVER.lock();
        if driver.is_some() {
            return Err(EEXIST);
        }
        *driver = Some(ops);
    }
    let mut deferred = false;
    for index in 0..crate::cpu::nr_cpu_ids() {
        let Some(cpu) = CpuId::from_u32(index) else {
            continue;
        };
        if crate::cpu::from_cpu(cpu).is_err() || shared_of(cpu).is_some() {
            continue;
        }
        match online(ops, cpu) {
            Ok(shared) => {
                add_files(&shared);
                POLICIES.lock().push(shared.clone());
                let cdev = register_cooling(&shared);
                *shared.cdev.lock() = cdev;
            }
            Err(error) => {
                deferred |= error == EPROBE_DEFER;
                crate::pr_warn!(
                    "cpufreq: {}: cpu{index}: {error:?}\n",
                    ops.name.to_str().unwrap_or("driver")
                );
            }
        }
    }
    if POLICIES.lock().is_empty() {
        *DRIVER.lock() = None;
        return Err(if deferred { EPROBE_DEFER } else { ENODEV });
    }
    Ok(())
}

/// Tear the policies down and forget the driver.
fn unregister(ops: &'static Ops) {
    // Each use of a generic driver's `&Self::OPS` may be its own copy, so
    // the driver is known by its name. It stays registered until its
    // policies are gone, so no other driver comes in meanwhile.
    if !DRIVER.lock().is_some_and(|driver| driver.name == ops.name) {
        return;
    }
    let policies = core::mem::take(&mut *POLICIES.lock());
    for shared in policies {
        // Unregistering the cooling device lifts its cap, through the
        // policy's lock: so before taking it.
        let cdev = shared.cdev.lock().take();
        drop(cdev);
        remove_files(&shared);
        let mut policy = shared.policy.lock();
        let data = policy.driver_data.take();
        if let Some(exit) = ops.exit {
            let _ = exit(&mut policy, data);
        }
    }
    *DRIVER.lock() = None;
}

/// The frequency of the policy CPU `cpu` is in, in kHz, as last set
/// (`cpufreq_quick_get`); 0 without one.
pub fn quick_get(cpu: CpuId) -> u32 {
    shared_of(cpu).map_or(0, |shared| shared.policy.lock().cur)
}

fn khz_list(values: impl Iterator<Item = u32>) -> String {
    let mut text = String::new();
    for value in values {
        let _ = write!(text, "{value} ");
    }
    text.push('\n');
    text
}

fn cpu_list(mask: &Cpumask) -> String {
    khz_list(mask.iter().map(|cpu| cpu.as_u32()))
}

fn policy_dir(id: u32) -> String {
    format!("devices/system/cpu/cpufreq/policy{id}")
}

/// A policy's attribute file.
struct Attr {
    shared: Weak<Shared>,
    show: fn(&mut Policy) -> String,
    store: Option<fn(&mut Policy, &str) -> Result>,
}

impl Attribute for Attr {
    fn show(&self) -> String {
        self.shared
            .upgrade()
            .map_or_else(String::new, |shared| (self.show)(&mut shared.policy.lock()))
    }

    fn store(&self, text: &str) -> core::result::Result<(), kestrel_vfs::Errno> {
        let (Some(shared), Some(store)) = (self.shared.upgrade(), self.store) else {
            return Err(kestrel_vfs::Errno::EACCES);
        };
        let result = store(&mut shared.policy.lock(), text.trim());
        result.map_err(|error: Error| kestrel_vfs::Errno((-error.to_errno()) as u16))
    }
}

fn parse_khz(text: &str) -> Result<u32> {
    text.parse().map_err(|_| EINVAL)
}

fn store_min(policy: &mut Policy, text: &str) -> Result {
    policy.user_min = parse_khz(text)?;
    set_limits(policy)
}

fn store_max(policy: &mut Policy, text: &str) -> Result {
    policy.user_max = parse_khz(text)?;
    set_limits(policy)
}

fn store_governor(policy: &mut Policy, text: &str) -> Result {
    let governor = GOVERNORS
        .into_iter()
        .find(|governor| governor.name() == text)
        .ok_or(EINVAL)?;
    if policy.ops.setpolicy.is_some() {
        return Err(EINVAL);
    }
    start_governor(policy, governor)
}

fn store_setspeed(policy: &mut Policy, text: &str) -> Result {
    if policy.governor != Governor::Userspace {
        return Err(EINVAL);
    }
    policy.setspeed = parse_khz(text)?;
    driver_target(policy, policy.setspeed, Relation::Low(false))
}

type Show = fn(&mut Policy) -> String;
type Store = fn(&mut Policy, &str) -> Result;

/// The files of `policyN` (Linux's `cpufreq_attrs` and the table's).
fn add_files(shared: &Arc<Shared>) {
    let dir = policy_dir(shared.id);
    let mut files: Vec<(&str, Show, Option<Store>)> = rust_alloc::vec![
        ("affected_cpus", |p| cpu_list(&p.cpus), None),
        ("related_cpus", |p| cpu_list(&p.related_cpus), None),
        ("cpuinfo_min_freq", |p| format!("{}\n", p.cpuinfo_min), None),
        ("cpuinfo_max_freq", |p| format!("{}\n", p.cpuinfo_max), None),
        (
            "cpuinfo_transition_latency",
            |p| format!("{}\n", p.transition_latency_ns),
            None,
        ),
        ("scaling_cur_freq", |p| format!("{}\n", p.cur), None),
        (
            "scaling_min_freq",
            |p| format!("{}\n", p.min),
            Some(store_min)
        ),
        (
            "scaling_max_freq",
            |p| format!("{}\n", p.max),
            Some(store_max)
        ),
        (
            "scaling_driver",
            |p| format!("{}\n", p.ops.name.to_str().unwrap_or("")),
            None,
        ),
        (
            "scaling_governor",
            |p| format!("{}\n", p.governor.name()),
            Some(store_governor),
        ),
        ("scaling_available_governors", |_| governor_names(), None,),
        (
            "scaling_setspeed",
            |p| {
                if p.governor == Governor::Userspace {
                    format!("{}\n", p.setspeed)
                } else {
                    String::from("<unsupported>\n")
                }
            },
            Some(store_setspeed),
        ),
    ];
    let shared_policy = shared.policy.lock();
    if shared_policy.ops.get.is_some() {
        files.push((
            "cpuinfo_cur_freq",
            |p| match p.ops.get.map(|get| get(p)) {
                Some(Ok(freq)) => format!("{freq}\n"),
                _ => String::from("<unknown>\n"),
            },
            None,
        ));
    }
    if let Some(table) = shared_policy.freq_table.as_ref() {
        files.push((
            "scaling_available_frequencies",
            |p| {
                let table = p.freq_table.clone();
                khz_list(table.iter().flat_map(|table| {
                    table
                        .valid()
                        .filter(|(_, entry)| entry.flags & BOOST_FREQ == 0)
                        .map(|(_, entry)| entry.frequency)
                        .collect::<Vec<u32>>()
                }))
            },
            None,
        ));
        if table
            .valid()
            .any(|(_, entry)| entry.flags & BOOST_FREQ != 0)
        {
            files.push((
                "scaling_boost_frequencies",
                |p| {
                    let table = p.freq_table.clone();
                    khz_list(table.iter().flat_map(|table| {
                        table
                            .valid()
                            .filter(|(_, entry)| entry.flags & BOOST_FREQ != 0)
                            .map(|(_, entry)| entry.frequency)
                            .collect::<Vec<u32>>()
                    }))
                },
                None,
            ));
        }
    }
    let related = shared_policy.related_cpus;
    drop(shared_policy);
    for (name, show, store) in files {
        let mode = if store.is_some() { 0o644 } else { 0o444 };
        let attribute = Arc::new(Attr {
            shared: Arc::downgrade(shared),
            show,
            store,
        });
        if let Err(error) = sysfs::create_file(&format!("{dir}/{name}"), mode, attribute) {
            crate::pr_warn!("cpufreq: {dir}/{name}: {error:?}\n");
        }
    }
    for cpu in related.iter() {
        let link = format!("devices/system/cpu/cpu{}/cpufreq", cpu.as_u32());
        let _ = sysfs::create_link(&link, &format!("../cpufreq/policy{}", shared.id));
    }
}

fn governor_names() -> String {
    let mut text = String::new();
    for governor in GOVERNORS {
        let _ = write!(text, "{} ", governor.name());
    }
    text.push('\n');
    text
}

fn remove_files(shared: &Shared) {
    let related = shared.policy.lock().related_cpus;
    for cpu in related.iter() {
        let _ = sysfs::remove(&format!("devices/system/cpu/cpu{}/cpufreq", cpu.as_u32()));
    }
    let _ = sysfs::remove(&policy_dir(shared.id));
}

#[cfg(test)]
mod tests;
