// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Clocks: the consumer API of Linux's Rust crate ([`Clk`],
//! [`OptionalClk`], [`Hertz`]), and a clock framework behind it.
//!
//! Linux's clock framework is C, so the provider side here ([`provider`])
//! is Kestrel's, shaped like Linux's so that clock drivers translate
//! directly: [`provider::ClkOps`] is `struct clk_ops`,
//! [`provider::ClkInitData`] is `struct clk_init_data` with
//! `struct clk_parent_data` parents, [`provider::register`] is
//! `clk_hw_register`, and [`provider::add_hw_provider`] is
//! `of_clk_add_hw_provider`.
//!
//! The semantics are Linux's: a clock is prepared and enabled by count,
//! and its parent is prepared and enabled first; its rate is what its
//! operations make of its parent's; setting a rate asks the clock (and,
//! with `CLK_SET_RATE_PARENT`, its parent) what it can do. A consumer
//! finds its clocks through its node's `clocks` and `clock-names`; a
//! provider that has not registered yet makes the lookup fail with
//! `EPROBE_DEFER`, so the consumer's probe is retried later.
//!
//! Two differences: rates are worked out from the hardware on every
//! call instead of cached, and enabling may sleep (one lock covers both
//! preparing and enabling).

use core::ffi::c_ulong;

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::{FwNode, FwNodeReferenceArgs, NArgs};
use crate::error::{EINVAL, ENOENT, EPROBE_DEFER, Result};
use crate::str::CStr;

/// A frequency in hertz.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hertz(pub c_ulong);

impl Hertz {
    /// `khz` kilohertz.
    pub const fn from_khz(khz: c_ulong) -> Hertz {
        Hertz(khz * 1_000)
    }
    /// `mhz` megahertz.
    pub const fn from_mhz(mhz: c_ulong) -> Hertz {
        Hertz(mhz * 1_000_000)
    }
    /// `ghz` gigahertz.
    pub const fn from_ghz(ghz: c_ulong) -> Hertz {
        Hertz(ghz * 1_000_000_000)
    }
    /// In hertz.
    pub const fn as_hz(&self) -> c_ulong {
        self.0
    }
    /// In kilohertz, rounded down.
    pub const fn as_khz(&self) -> c_ulong {
        self.0 / 1_000
    }
    /// In megahertz, rounded down.
    pub const fn as_mhz(&self) -> c_ulong {
        self.0 / 1_000_000
    }
    /// In gigahertz, rounded down.
    pub const fn as_ghz(&self) -> c_ulong {
        self.0 / 1_000_000_000
    }
}

impl From<Hertz> for c_ulong {
    fn from(hertz: Hertz) -> c_ulong {
        hertz.0
    }
}

/// The clock providers, Kestrel's side of Linux's clock framework.
pub mod provider {
    use core::sync::atomic::{AtomicU32, Ordering};

    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    use crate::device::property::FwNode;
    use crate::error::{EINVAL, Result};
    use crate::str::CString;
    use crate::sync::Mutex;

    /// Clock flags, Linux's `CLK_*`.
    pub mod flags {
        /// Must be gated across a rate change.
        pub const CLK_SET_RATE_GATE: u32 = 1 << 0;
        /// Must be gated across a re-parent.
        pub const CLK_SET_PARENT_GATE: u32 = 1 << 1;
        /// A rate change goes up to the parent.
        pub const CLK_SET_RATE_PARENT: u32 = 1 << 2;
        /// Not gated when unused.
        pub const CLK_IGNORE_UNUSED: u32 = 1 << 3;
        /// The rate is never cached.
        pub const CLK_GET_RATE_NOCACHE: u32 = 1 << 6;
        /// A rate change keeps the parent.
        pub const CLK_SET_RATE_NO_REPARENT: u32 = 1 << 7;
        /// Never gated: prepared and enabled when registered.
        pub const CLK_IS_CRITICAL: u32 = 1 << 11;
        /// The parent is enabled while the clock's operations run.
        pub const CLK_OPS_PARENT_ENABLE: u32 = 1 << 12;
    }

    /// A rate a clock is asked for, and what it can do about it: Linux's
    /// `struct clk_rate_request`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RateRequest {
        /// The rate asked for; set to the rate the clock will have.
        pub rate: u64,
        pub min_rate: u64,
        pub max_rate: u64,
        /// The rate the parent needs for it.
        pub best_parent_rate: u64,
        /// Which parent, by index, if the clock would change parent.
        pub best_parent: Option<u8>,
    }

    /// What a clock does, Linux's `struct clk_ops`. A clock implements the
    /// operations it has; the defaults are what Linux does without them.
    pub trait ClkOps: Send + Sync + 'static {
        /// Prepare the clock (may sleep).
        fn prepare(&self) -> Result {
            Ok(())
        }
        /// Undo [`prepare`](ClkOps::prepare).
        fn unprepare(&self) {}
        /// Enable the clock.
        fn enable(&self) -> Result {
            Ok(())
        }
        /// Disable the clock.
        fn disable(&self) {}
        /// Whether the hardware has the clock on, if it can tell.
        fn is_enabled(&self) -> Option<bool> {
            None
        }
        /// The clock's rate given its parent's.
        fn recalc_rate(&self, parent_rate: u64) -> u64 {
            parent_rate
        }
        /// Work out what `request` can get. Without this operation a
        /// clock keeps its rate, or passes the request to its parent with
        /// `CLK_SET_RATE_PARENT`; [`determine_rate_default`] does that.
        fn determine_rate(&self, request: &mut RateRequest, flags: u32, current: u64) -> Result {
            determine_rate_default(request, flags, current);
            Ok(())
        }
        /// Set the rate, which `determine_rate` allowed.
        fn set_rate(&self, rate: u64, parent_rate: u64) -> Result {
            let _ = (rate, parent_rate);
            Ok(())
        }
        /// Switch to parent `index` and set the rate together.
        fn set_rate_and_parent(&self, rate: u64, parent_rate: u64, index: u8) -> Result {
            self.set_parent(index)?;
            self.set_rate(rate, parent_rate)
        }
        /// The parent the hardware uses, by index.
        fn get_parent(&self) -> u8 {
            0
        }
        /// Switch to parent `index`.
        fn set_parent(&self, index: u8) -> Result {
            if index == 0 { Ok(()) } else { Err(EINVAL) }
        }
    }

    /// What a clock without `determine_rate` can do: keep its rate, or
    /// pass the rate to its parent.
    pub fn determine_rate_default(request: &mut RateRequest, flags: u32, current: u64) {
        if flags & flags::CLK_SET_RATE_PARENT != 0 {
            request.best_parent_rate = request.rate;
        } else {
            request.rate = current;
        }
    }

    /// One possible parent of a clock, Linux's `struct clk_parent_data`:
    /// a registered clock, a name in the provider's `clock-names`, an
    /// index into its `clocks`, or a clock's global name. The first that
    /// is set and resolves wins.
    #[derive(Clone, Default)]
    pub struct ParentData {
        pub hw: Option<ClkHw>,
        pub fw_name: Option<&'static str>,
        pub name: Option<&'static str>,
        pub index: Option<u32>,
    }

    impl ParentData {
        /// The clock called `name`, globally.
        pub const fn name(name: &'static str) -> ParentData {
            ParentData {
                hw: None,
                fw_name: None,
                name: Some(name),
                index: None,
            }
        }

        /// The provider's clock input called `fw_name` in its
        /// `clock-names`, or else the clock called `name`.
        pub const fn fw_name(fw_name: &'static str, name: &'static str) -> ParentData {
            ParentData {
                hw: None,
                fw_name: Some(fw_name),
                name: Some(name),
                index: None,
            }
        }

        /// A registered clock.
        pub fn hw(hw: &ClkHw) -> ParentData {
            ParentData {
                hw: Some(hw.clone()),
                ..ParentData::default()
            }
        }
    }

    /// How a clock is made, Linux's `struct clk_init_data`.
    pub struct ClkInitData {
        pub name: CString,
        pub parents: Vec<ParentData>,
        pub flags: u32,
    }

    pub(super) struct Counts {
        pub(super) prepare: u32,
        pub(super) enable: u32,
    }

    /// A registered clock.
    pub struct ClkCore {
        pub(super) name: CString,
        pub(super) ops: Arc<dyn ClkOps>,
        pub(super) parents: Vec<ParentData>,
        pub(super) flags: u32,
        /// The provider's node, for parents named by `fw_name` or index.
        pub(super) node: Option<FwNode>,
        pub(super) counts: Mutex<Counts>,
        /// How many consumers hold it.
        pub(super) users: AtomicU32,
    }

    /// A clock as its provider holds it, Linux's `struct clk_hw`.
    #[derive(Clone)]
    pub struct ClkHw(pub(super) Arc<ClkCore>);

    impl ClkHw {
        /// The clock's name.
        pub fn name(&self) -> &crate::str::CStr {
            &self.0.name
        }

        /// The clock's rate, Linux's `clk_hw_get_rate`. Safe to call from
        /// a clock's own operations.
        pub fn get_rate(&self) -> u64 {
            super::rate_of(&self.0, 0)
        }

        /// How many parents it may have.
        pub fn num_parents(&self) -> usize {
            self.0.parents.len()
        }

        /// Parent `index`, if it has come, Linux's
        /// `clk_hw_get_parent_by_index`.
        pub fn parent_by_index(&self, index: usize) -> Option<ClkHw> {
            super::parent_core(&self.0, self.0.parents.get(index)?).map(ClkHw)
        }

        /// The parent it uses now, Linux's `clk_hw_get_parent`.
        pub fn parent(&self) -> Option<ClkHw> {
            super::current_parent(&self.0).map(ClkHw)
        }

        /// Whether a consumer has it prepared.
        pub fn is_prepared(&self) -> bool {
            self.0.counts.lock().prepare > 0
        }

        /// Whether a consumer has it enabled.
        pub fn is_enabled(&self) -> bool {
            self.0.counts.lock().enable > 0
        }

        /// How many consumers hold it.
        pub fn users(&self) -> u32 {
            self.0.users.load(Ordering::Acquire)
        }
    }

    /// Something that hands out clocks for a device tree node's
    /// `#clock-cells` arguments, as Linux's `of_clk_add_hw_provider`'s
    /// `get` callback does.
    pub trait ClkProvider: Send + Sync + 'static {
        /// The clock for `args`.
        fn get(&self, args: &[u64]) -> Result<ClkHw>;
    }

    /// A provider of one clock (`#clock-cells = <0>`), Linux's
    /// `of_clk_hw_simple_get`.
    pub struct Simple(pub ClkHw);

    impl ClkProvider for Simple {
        fn get(&self, _args: &[u64]) -> Result<ClkHw> {
            Ok(self.0.clone())
        }
    }

    /// A provider of clocks numbered by their one argument, Linux's
    /// `of_clk_hw_onecell_get`.
    pub struct OneCell(pub Vec<Option<ClkHw>>);

    impl ClkProvider for OneCell {
        fn get(&self, args: &[u64]) -> Result<ClkHw> {
            let index = *args.first().ok_or(EINVAL)? as usize;
            self.0.get(index).cloned().flatten().ok_or(EINVAL)
        }
    }

    /// Register a clock, Linux's `clk_hw_register`. `node` is the
    /// provider's device tree node, for parents it names. A critical
    /// clock is prepared and enabled at once.
    pub fn register(
        node: Option<&FwNode>,
        init: ClkInitData,
        ops: Arc<dyn ClkOps>,
    ) -> Result<ClkHw> {
        let core = Arc::new(ClkCore {
            name: init.name,
            ops,
            parents: init.parents,
            flags: init.flags,
            node: node.cloned(),
            counts: crate::sync::Mutex::__new(Counts {
                prepare: 0,
                enable: 0,
            }),
            users: AtomicU32::new(0),
        });
        {
            let mut lists = super::LISTS.lock();
            if lists.clocks.iter().any(|clock| clock.name == core.name) {
                return Err(EINVAL);
            }
            lists.clocks.push(core.clone());
        }
        if core.flags & flags::CLK_IS_CRITICAL != 0 {
            let _change = super::CHANGE.lock();
            super::prepare_locked(&core)?;
            super::enable_locked(&core)?;
        }
        Ok(ClkHw(core))
    }

    /// Remove a clock registered with [`register`].
    pub fn unregister(hw: &ClkHw) {
        super::LISTS
            .lock()
            .clocks
            .retain(|clock| !Arc::ptr_eq(clock, &hw.0));
    }

    /// Hand out clocks for `node`, Linux's `of_clk_add_hw_provider`.
    /// Consumers waiting for it (`EPROBE_DEFER`) find it from now on.
    pub fn add_hw_provider(node: &FwNode, provider: Arc<dyn ClkProvider>) {
        let mut lists = super::LISTS.lock();
        lists.providers.retain(|(path, _)| &**path != node.path());
        lists.providers.push((Arc::from(node.path()), provider));
    }

    /// Stop handing out clocks for `node`.
    pub fn del_provider(node: &FwNode) {
        super::LISTS
            .lock()
            .providers
            .retain(|(path, _)| &**path != node.path());
    }

    /// The registered clock called `name`, Linux's
    /// `__clk_get_hw(__clk_lookup(name))`.
    pub fn lookup(name: &str) -> Option<ClkHw> {
        super::LISTS
            .lock()
            .clocks
            .iter()
            .find(|clock| clock.name.to_bytes() == name.as_bytes())
            .cloned()
            .map(ClkHw)
    }

    /// The clock `node`'s `clocks` property names under `name` in
    /// `clock-names`, or entry 0 without a name: what a provider's
    /// `fw_name` parents resolve to.
    pub fn of_clk_get(node: &FwNode, name: Option<&str>) -> Result<ClkHw> {
        super::resolve(node, name).map(ClkHw)
    }
}

use provider::{ClkCore, ClkHw, ClkProvider, ParentData, RateRequest};

pub(crate) struct Lists {
    clocks: Vec<Arc<ClkCore>>,
    providers: Vec<(Arc<str>, Arc<dyn ClkProvider>)>,
}

/// The registered clocks and providers. Held only to look something up,
/// never while a clock's operations run.
pub(crate) static LISTS: kestrel_core::sync::SpinLock<Lists> =
    kestrel_core::sync::SpinLock::new(Lists {
        clocks: Vec::new(),
        providers: Vec::new(),
    });

/// Orders the changes to the tree: preparing, enabling, rates, parents.
/// Operations run under it, so a clock's operations must not prepare,
/// enable or set rates through the consumer API (reading rates and
/// parents through [`ClkHw`] is fine).
pub(crate) static CHANGE: crate::sync::Mutex<()> = crate::sync::Mutex::__new(());

fn provider_of(path: &str) -> Option<Arc<dyn ClkProvider>> {
    LISTS
        .lock()
        .providers
        .iter()
        .find(|(provider, _)| **provider == *path)
        .map(|(_, provider)| provider.clone())
}

/// The clock `node`'s `clocks` entry called `name` (or entry 0) is.
fn resolve(node: &FwNode, name: Option<&str>) -> Result<Arc<ClkCore>> {
    let index = match name {
        Some(name) => {
            let wanted = crate::str::CString::try_from_str(name)?;
            node.property_match_string(c"clock-names", &wanted)
                .map_err(|_| ENOENT)?
        }
        None => 0,
    };
    let reference =
        node.property_get_reference_args(c"clocks", NArgs::Prop(c"#clock-cells"), index as u32)?;
    // A provider that has not come yet: try again later.
    let provider = provider_of(reference.fwnode().path()).ok_or(EPROBE_DEFER)?;
    Ok(provider.get(reference.as_slice())?.0)
}

/// The clock `parent` of `core` resolves to, if it has come.
fn parent_core(core: &ClkCore, parent: &ParentData) -> Option<Arc<ClkCore>> {
    if let Some(hw) = &parent.hw {
        return Some(hw.0.clone());
    }
    let from_node = core.node.as_ref().and_then(|node| {
        let index = match (parent.fw_name, parent.index) {
            (Some(name), _) => {
                let wanted = crate::str::CString::try_from_str(name).ok()?;
                node.property_match_string(c"clock-names", &wanted).ok()?
            }
            (None, Some(index)) => index as usize,
            (None, None) => return None,
        };
        let reference = node
            .property_get_reference_args(c"clocks", NArgs::Prop(c"#clock-cells"), index as u32)
            .ok()?;
        let provider = provider_of(reference.fwnode().path())?;
        Some(provider.get(reference.as_slice()).ok()?.0)
    });
    from_node.or_else(|| {
        let name = parent.name?;
        LISTS
            .lock()
            .clocks
            .iter()
            .find(|clock| clock.name.to_bytes() == name.as_bytes())
            .cloned()
    })
}

/// The parent `core` uses now.
fn current_parent(core: &ClkCore) -> Option<Arc<ClkCore>> {
    let index = if core.parents.len() > 1 {
        core.ops.get_parent() as usize
    } else {
        0
    };
    parent_core(core, core.parents.get(index)?)
}

/// The rate of `core`, from its parent's.
fn rate_of(core: &ClkCore, depth: u32) -> u64 {
    let parent_rate = match current_parent(core) {
        Some(parent) if depth < 64 => rate_of(&parent, depth + 1),
        _ => 0,
    };
    core.ops.recalc_rate(parent_rate)
}

fn prepare_locked(core: &Arc<ClkCore>) -> Result {
    let first = core.counts.lock().prepare == 0;
    if first {
        if let Some(parent) = current_parent(core) {
            prepare_locked(&parent)?;
        }
        if let Err(error) = core.ops.prepare() {
            if let Some(parent) = current_parent(core) {
                unprepare_locked(&parent);
            }
            return Err(error);
        }
    }
    core.counts.lock().prepare += 1;
    Ok(())
}

fn unprepare_locked(core: &Arc<ClkCore>) {
    let last = {
        let mut counts = core.counts.lock();
        if counts.prepare == 0 {
            return;
        }
        counts.prepare -= 1;
        counts.prepare == 0
    };
    if last {
        core.ops.unprepare();
        if let Some(parent) = current_parent(core) {
            unprepare_locked(&parent);
        }
    }
}

fn enable_locked(core: &Arc<ClkCore>) -> Result {
    let first = {
        let counts = core.counts.lock();
        if counts.prepare == 0 {
            // Linux warns: enabling an unprepared clock is a bug.
            return Err(EINVAL);
        }
        counts.enable == 0
    };
    if first {
        if let Some(parent) = current_parent(core) {
            enable_locked(&parent)?;
        }
        if let Err(error) = core.ops.enable() {
            if let Some(parent) = current_parent(core) {
                disable_locked(&parent);
            }
            return Err(error);
        }
    }
    core.counts.lock().enable += 1;
    Ok(())
}

fn disable_locked(core: &Arc<ClkCore>) {
    let last = {
        let mut counts = core.counts.lock();
        if counts.enable == 0 {
            return;
        }
        counts.enable -= 1;
        counts.enable == 0
    };
    if last {
        core.ops.disable();
        if let Some(parent) = current_parent(core) {
            disable_locked(&parent);
        }
    }
}

/// The rate `core` would get if asked for `rate`, changing nothing:
/// Linux's `clk_core_round_rate_nolock`. A clock that passes its rate to
/// its parent (`CLK_SET_RATE_PARENT`) gets what the parent would.
fn round_locked(core: &Arc<ClkCore>, rate: u64, depth: u32) -> Result<u64> {
    if depth > 64 {
        return Err(EINVAL);
    }
    let parent = current_parent(core);
    let parent_rate = parent.as_ref().map_or(0, |parent| rate_of(parent, 0));
    let mut request = RateRequest {
        rate,
        min_rate: 0,
        max_rate: u64::MAX,
        best_parent_rate: parent_rate,
        best_parent: None,
    };
    let current = core.ops.recalc_rate(parent_rate);
    core.ops.determine_rate(&mut request, core.flags, current)?;
    if core.flags & provider::flags::CLK_SET_RATE_PARENT != 0
        && request.best_parent.is_none()
        && request.rate == request.best_parent_rate
        && let Some(parent) = &parent
    {
        return round_locked(parent, request.best_parent_rate, depth + 1);
    }
    Ok(request.rate)
}

fn set_rate_locked(core: &Arc<ClkCore>, rate: u64, depth: u32) -> Result {
    if depth > 64 {
        return Err(EINVAL);
    }
    let current_index = if core.parents.len() > 1 {
        core.ops.get_parent()
    } else {
        0
    };
    let parent = current_parent(core);
    let parent_rate = parent.as_ref().map_or(0, |parent| rate_of(parent, 0));
    let mut request = RateRequest {
        rate,
        min_rate: 0,
        max_rate: u64::MAX,
        best_parent_rate: parent_rate,
        best_parent: None,
    };
    let current = core.ops.recalc_rate(parent_rate);
    core.ops.determine_rate(&mut request, core.flags, current)?;

    // The parent the clock will have, and its rate.
    let new_index = request.best_parent.unwrap_or(current_index);
    let new_parent = if new_index == current_index {
        parent
    } else {
        let data = core.parents.get(new_index as usize).ok_or(EINVAL)?;
        Some(parent_core(core, data).ok_or(EPROBE_DEFER)?)
    };
    if core.flags & provider::flags::CLK_SET_RATE_PARENT != 0
        && let Some(new_parent) = &new_parent
        && rate_of(new_parent, 0) != request.best_parent_rate
    {
        set_rate_locked(new_parent, request.best_parent_rate, depth + 1)?;
    }
    let parent_rate = new_parent.as_ref().map_or(0, |parent| rate_of(parent, 0));
    if new_index == current_index {
        return core.ops.set_rate(request.rate, parent_rate);
    }
    // The new parent takes over what the clock holds of the old one.
    let (prepared, enabled) = {
        let counts = core.counts.lock();
        (counts.prepare > 0, counts.enable > 0)
    };
    if let Some(new_parent) = &new_parent {
        if prepared {
            prepare_locked(new_parent)?;
        }
        if enabled {
            enable_locked(new_parent)?;
        }
    }
    let old_parent = current_parent(core);
    core.ops
        .set_rate_and_parent(request.rate, parent_rate, new_index)?;
    if let Some(old_parent) = old_parent {
        if enabled {
            disable_locked(&old_parent);
        }
        if prepared {
            unprepare_locked(&old_parent);
        }
    }
    Ok(())
}

/// A clock a consumer holds, Linux's `struct clk`. Dropping it undoes
/// whatever the consumer left prepared or enabled.
pub struct Clk {
    core: Arc<ClkCore>,
    prepared: core::sync::atomic::AtomicU32,
    enabled: core::sync::atomic::AtomicU32,
}

impl Clk {
    /// The clock of `dev` called `name` in its `clock-names` (or its
    /// first clock). `EPROBE_DEFER` if its provider has not come yet.
    pub fn get(dev: &Device, name: Option<&CStr>) -> Result<Clk> {
        let node = dev.fwnode().ok_or(ENOENT)?;
        let name = match name {
            Some(name) => Some(name.to_str().map_err(|_| EINVAL)?),
            None => None,
        };
        Ok(Clk::from_core(resolve(node, name)?))
    }

    /// A consumer's handle on a provider's clock, for code that has the
    /// clock itself (Linux's `clk_hw_get_clk`).
    pub fn from_hw(hw: &ClkHw) -> Clk {
        Clk::from_core(hw.0.clone())
    }

    fn from_core(core: Arc<ClkCore>) -> Clk {
        core.users
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        Clk {
            core,
            prepared: core::sync::atomic::AtomicU32::new(0),
            enabled: core::sync::atomic::AtomicU32::new(0),
        }
    }

    /// Enable the clock, which must be prepared.
    pub fn enable(&self) -> Result {
        let _change = CHANGE.lock();
        enable_locked(&self.core)?;
        self.enabled
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        Ok(())
    }

    /// Disable the clock.
    pub fn disable(&self) {
        let _change = CHANGE.lock();
        if self
            .enabled
            .try_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |count| count.checked_sub(1),
            )
            .is_ok()
        {
            disable_locked(&self.core);
        }
    }

    /// Prepare the clock.
    pub fn prepare(&self) -> Result {
        let _change = CHANGE.lock();
        prepare_locked(&self.core)?;
        self.prepared
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        Ok(())
    }

    /// Unprepare the clock.
    pub fn unprepare(&self) {
        let _change = CHANGE.lock();
        if self
            .prepared
            .try_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |count| count.checked_sub(1),
            )
            .is_ok()
        {
            unprepare_locked(&self.core);
        }
    }

    /// Prepare and enable the clock.
    pub fn prepare_enable(&self) -> Result {
        self.prepare()?;
        if let Err(error) = self.enable() {
            self.unprepare();
            return Err(error);
        }
        Ok(())
    }

    /// Disable and unprepare the clock.
    pub fn disable_unprepare(&self) {
        self.disable();
        self.unprepare();
    }

    /// The clock's rate.
    pub fn rate(&self) -> Hertz {
        Hertz(rate_of(&self.core, 0) as c_ulong)
    }

    /// The rate the clock would get if asked for `rate`, changing
    /// nothing: `clk_round_rate`. 0 if it cannot tell.
    pub fn round_rate(&self, rate: Hertz) -> Hertz {
        let _change = CHANGE.lock();
        Hertz(round_locked(&self.core, rate.0, 0).unwrap_or(0) as c_ulong)
    }

    /// Set the clock's rate, as close to `rate` as it can.
    pub fn set_rate(&self, rate: Hertz) -> Result {
        let _change = CHANGE.lock();
        set_rate_locked(&self.core, rate.0, 0)
    }

    /// The clock's name.
    pub fn name(&self) -> &CStr {
        &self.core.name
    }
}

impl Drop for Clk {
    fn drop(&mut self) {
        let _change = CHANGE.lock();
        for _ in 0..*self.enabled.get_mut() {
            disable_locked(&self.core);
        }
        for _ in 0..*self.prepared.get_mut() {
            unprepare_locked(&self.core);
        }
        self.core
            .users
            .fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Every clock of `dev`, in the order of its `clocks` (Linux's
/// `clk_bulk_get_all`): none if it names none, `EPROBE_DEFER` while a
/// provider has not come.
pub fn bulk_get_all(dev: &Device) -> Result<Vec<Clk>> {
    let Some(node) = dev.fwnode() else {
        return Ok(Vec::new());
    };
    let mut clks = Vec::new();
    for index in 0.. {
        match of_get(node, index) {
            Ok(clk) => clks.push(clk),
            Err(error) if error == ENOENT => break,
            Err(error) => return Err(error),
        }
    }
    Ok(clks)
}

/// Entry `index` of `node`'s `clocks` (Linux's `of_clk_get`): `ENOENT`
/// past the last, `EPROBE_DEFER` while its provider has not come.
pub fn of_get(node: &FwNode, index: u32) -> Result<Clk> {
    of_get_from_provider(&clock_reference(node, c"clocks", index)?)
}

fn clock_reference(node: &FwNode, list: &CStr, index: u32) -> Result<FwNodeReferenceArgs> {
    node.property_get_reference_args(list, NArgs::Prop(c"#clock-cells"), index)
}

/// The clock a reference names (Linux's `of_clk_get_from_provider`).
fn of_get_from_provider(reference: &FwNodeReferenceArgs) -> Result<Clk> {
    let provider = provider_of(reference.fwnode().path()).ok_or(EPROBE_DEFER)?;
    Ok(Clk::from_core(provider.get(reference.as_slice())?.0))
}

/// Give the clocks in `node`'s `assigned-clocks` the rates in its
/// `assigned-clock-rates`, where they are not 0 (Linux's
/// `of_clk_set_defaults`; its `assigned-clock-parents` are not handled).
/// The bus does this before a device's driver is probed. A rate a clock
/// cannot have is reported and otherwise ignored; an error means that a
/// clock is not there (yet).
///
/// Clocks the node itself provides are left alone: they come with the
/// driver that is about to be probed.
pub(crate) fn set_defaults(node: &FwNode) -> Result {
    let rates = c"assigned-clock-rates";
    if !node.property_present(rates) {
        return Ok(());
    }
    let count = node.property_count_elem::<u32>(rates)?;
    let rates = node
        .property_read_array_vec::<u32>(rates, count)?
        .optional()
        .ok_or(EINVAL)?;
    for (index, &rate) in rates.iter().enumerate() {
        if rate == 0 {
            continue;
        }
        let reference = match clock_reference(node, c"assigned-clocks", index as u32) {
            Ok(reference) => reference,
            Err(error) if error == ENOENT => continue,
            Err(error) => return Err(error),
        };
        if reference.fwnode().path() == node.path() {
            return Ok(());
        }
        let clk = of_get_from_provider(&reference)?;
        if let Err(error) = clk.set_rate(Hertz(rate.into())) {
            crate::pr_err!(
                "clk: couldn't set {} clk rate to {rate} ({error:?}), current rate: {}\n",
                clk.name(),
                clk.rate().0
            );
        }
    }
    Ok(())
}

/// Prepare and enable each clock, in order; on a failure, undo the
/// clocks done (Linux's `clk_bulk_prepare_enable`).
pub fn bulk_prepare_enable(clks: &[Clk]) -> Result {
    for (count, clk) in clks.iter().enumerate() {
        if let Err(error) = clk.prepare_enable() {
            bulk_disable_unprepare(&clks[..count]);
            return Err(error);
        }
    }
    Ok(())
}

/// Disable and unprepare each clock, last first (Linux's
/// `clk_bulk_disable_unprepare`).
pub fn bulk_disable_unprepare(clks: &[Clk]) {
    for clk in clks.iter().rev() {
        clk.disable_unprepare();
    }
}

/// Turn off the clocks the hardware has on that nobody uses, Linux's
/// `clk_disable_unused` (run late in boot, once the drivers have taken
/// their clocks): a clock not enabled through the framework, without
/// `CLK_IGNORE_UNUSED`, that its `is_enabled` says is on, is disabled,
/// children before their parents. With `ignore` (Linux's
/// `clk_ignore_unused` on the command line) nothing is touched. The
/// names of the clocks turned off, or that would have been.
///
/// Linux also unprepares clocks its `is_prepared` operation says are
/// prepared; the operations here have none, which Linux takes as "not
/// prepared", so there is nothing to unprepare.
pub fn disable_unused(ignore: bool) -> Vec<crate::str::CString> {
    if ignore {
        crate::pr_warn!("Not disabling unused clocks\n");
    } else {
        crate::pr_info!("Disabling unused clocks\n");
    }
    let _change = CHANGE.lock();
    let mut clocks: Vec<(u32, Arc<ClkCore>)> = LISTS
        .lock()
        .clocks
        .iter()
        .map(|core| (0, core.clone()))
        .collect();
    for (depth, core) in clocks.iter_mut() {
        let mut parent = current_parent(core);
        while let Some(above) = parent {
            *depth += 1;
            if *depth >= 64 {
                break;
            }
            parent = current_parent(&above);
        }
    }
    // Deepest first: a clock goes before its parent, as Linux walks each
    // subtree from its leaves.
    clocks.sort_by_key(|(depth, _)| core::cmp::Reverse(*depth));
    let mut names = Vec::new();
    for (_, core) in &clocks {
        // The parent runs while the clock's operations do.
        let parent = (core.flags & provider::flags::CLK_OPS_PARENT_ENABLE != 0)
            .then(|| current_parent(core))
            .flatten()
            .filter(|parent| prepare_locked(parent).is_ok())
            .filter(|parent| {
                let enabled = enable_locked(parent).is_ok();
                if !enabled {
                    unprepare_locked(parent);
                }
                enabled
            });
        let unused = core.counts.lock().enable == 0
            && core.flags & provider::flags::CLK_IGNORE_UNUSED == 0
            && core.ops.is_enabled() == Some(true);
        if unused {
            if !ignore {
                core.ops.disable();
            }
            names.push(core.name.clone());
        }
        if let Some(parent) = parent {
            disable_locked(&parent);
            unprepare_locked(&parent);
        }
    }
    names
}

/// A clock a device may not have: [`OptionalClk::get`] succeeds without
/// one, and then every operation does nothing.
pub struct OptionalClk(Option<Clk>);

impl OptionalClk {
    /// The clock called `name`, if the device has one.
    pub fn get(dev: &Device, name: Option<&CStr>) -> Result<OptionalClk> {
        match Clk::get(dev, name) {
            Ok(clk) => Ok(OptionalClk(Some(clk))),
            Err(error) if error == ENOENT => Ok(OptionalClk(None)),
            Err(error) => Err(error),
        }
    }

    /// Prepare and enable the clock, if there is one.
    pub fn prepare_enable(&self) -> Result {
        self.0.as_ref().map_or(Ok(()), Clk::prepare_enable)
    }

    /// Disable and unprepare the clock, if there is one.
    pub fn disable_unprepare(&self) {
        if let Some(clk) = &self.0 {
            clk.disable_unprepare()
        }
    }

    /// The clock's rate, or 0 without one.
    pub fn rate(&self) -> Hertz {
        self.0.as_ref().map_or(Hertz(0), Clk::rate)
    }

    /// The clock, if there is one.
    pub fn clk(&self) -> Option<&Clk> {
        self.0.as_ref()
    }
}

/// Linux's `fixed-clock` and `fixed-factor-clock` device tree nodes,
/// which Linux registers early (`of_clk_init`): clocks of a fixed rate,
/// and clocks at a fixed ratio of their parent.
pub mod fixed {
    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    use super::provider::{self, ClkInitData, ClkOps, ParentData, Simple};
    use crate::device::property::FwNode;
    use crate::error::Result;
    use crate::str::CString;

    /// A clock of a fixed rate, Linux's `clk_fixed_rate`.
    pub struct FixedRate(pub u64);

    impl ClkOps for FixedRate {
        fn recalc_rate(&self, _parent_rate: u64) -> u64 {
            self.0
        }
    }

    /// A clock at `mult`/`div` of its parent, Linux's `clk_fixed_factor`.
    pub struct FixedFactor {
        pub mult: u64,
        pub div: u64,
    }

    impl ClkOps for FixedFactor {
        fn recalc_rate(&self, parent_rate: u64) -> u64 {
            parent_rate * self.mult / self.div.max(1)
        }
    }

    fn name_of(node: &FwNode) -> Result<CString> {
        match node
            .property_read::<CString>(c"clock-output-names")
            .optional()
        {
            Some(name) => Ok(name),
            None => CString::try_from_str(node.node().name().split('@').next().unwrap_or("clock")),
        }
    }

    /// Register every `fixed-clock` and `fixed-factor-clock` node of
    /// `root`'s tree and offer them to consumers. Returns how many.
    pub fn register_all(root: &FwNode) -> usize {
        let mut nodes = Vec::new();
        collect(root, &mut nodes);
        let mut count = 0;
        // Fixed rates first: fixed factors name them as parents.
        for node in nodes
            .iter()
            .filter(|node| node.node().is_compatible("fixed-clock"))
        {
            let Ok(name) = name_of(node) else { continue };
            let rate = node.property_read::<u32>(c"clock-frequency").or(0);
            let init = ClkInitData {
                name,
                parents: Vec::new(),
                flags: 0,
            };
            if let Ok(hw) =
                provider::register(Some(node), init, Arc::new(FixedRate(u64::from(rate))))
            {
                provider::add_hw_provider(node, Arc::new(Simple(hw)));
                count += 1;
            }
        }
        for node in nodes
            .iter()
            .filter(|node| node.node().is_compatible("fixed-factor-clock"))
        {
            let Ok(name) = name_of(node) else { continue };
            let mult = node.property_read::<u32>(c"clock-mult").or(1);
            let div = node.property_read::<u32>(c"clock-div").or(1);
            let init = ClkInitData {
                name,
                parents: Vec::from([ParentData {
                    index: Some(0),
                    ..ParentData::default()
                }]),
                flags: 0,
            };
            let ops = Arc::new(FixedFactor {
                mult: u64::from(mult),
                div: u64::from(div),
            });
            if let Ok(hw) = provider::register(Some(node), init, ops) {
                provider::add_hw_provider(node, Arc::new(Simple(hw)));
                count += 1;
            }
        }
        count
    }

    fn collect(node: &FwNode, out: &mut Vec<FwNode>) {
        for child in node.children() {
            if child.node().is_enabled()
                && (child.node().is_compatible("fixed-clock")
                    || child.node().is_compatible("fixed-factor-clock"))
            {
                out.push((*child).clone());
            }
            collect(&child, out);
        }
    }
}

#[cfg(test)]
mod tests;
