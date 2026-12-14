// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Power domains: Linux's generic power domains (`genpd`).
//!
//! A power domain is a part of the chip that can be powered on and off as
//! a whole, and often run at different performance levels (voltage
//! corners). Linux's Rust crate has no API for it yet; this one is
//! Kestrel's, shaped like Linux's C one so that providers translate
//! directly: a provider implements [`PowerDomainOps`] (`power_on`,
//! `power_off`, `set_performance_state`), makes [`GenericPmDomain`]s
//! (`pm_genpd_init`), may nest them (`pm_genpd_add_subdomain`), and
//! offers them for its device tree node ([`add_provider_simple`],
//! [`add_provider_onecell`]).
//!
//! As in Linux, the platform bus attaches a device to its power domain
//! before probe, when its node names exactly one (`power-domains`), and
//! powers the domain on; a device whose domain has no provider yet waits
//! (`EPROBE_DEFER`). Domains are counted: a domain is on while a device
//! in it, or a subdomain of it, is attached.
//!
//! A domain that was on when it was made (the boot loader left it on)
//! stays on, whatever its count, until its provider's `sync_state`
//! (Linux's `stay_on`): then every device that uses the provider has a
//! driver, which holds what it needs. Late in boot the domains that are
//! on with nobody in them and no such reason to stay are turned off
//! ([`power_off_unused`], Linux's `genpd_power_off_unused`).
//!
//! A consumer's performance state is a vote: the domain runs at the
//! highest vote. A device the bus attached votes through
//! [`set_performance_state`] (`dev_pm_genpd_set_performance_state`), as
//! the OPP core does for its `required-opps`.

use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::{FwNode, NArgs};
use crate::error::{EINVAL, ENODEV, EPROBE_DEFER, Result};
use crate::str::CString;
use crate::sync::Mutex;

/// What a power domain does, Linux's `genpd` callbacks.
pub trait PowerDomainOps: Send + Sync + 'static {
    /// Power the domain on.
    fn power_on(&self) -> Result {
        Ok(())
    }
    /// Power the domain off.
    fn power_off(&self) -> Result {
        Ok(())
    }
    /// Run the domain at performance state `state` (0 for none needed).
    fn set_performance_state(&self, state: u32) -> Result {
        let _ = state;
        Ok(())
    }
}

/// Flags of a domain, Linux's `GENPD_FLAG_*`.
pub mod flags {
    /// Never powered off (`GENPD_FLAG_ALWAYS_ON`).
    pub const GENPD_FLAG_ALWAYS_ON: u32 = 1 << 2;
}

/// Operations of a domain that is always on.
pub struct AlwaysOn;

impl PowerDomainOps for AlwaysOn {}

struct State {
    /// Whether the domain is on.
    on: bool,
    /// Devices and subdomains that need it on.
    users: u32,
    /// Performance votes by consumer.
    votes: Vec<(u64, u32)>,
    /// The state the domain runs at.
    performance: u32,
    /// Domains this one is inside.
    parents: Vec<GenericPmDomain>,
    /// On since it was made, and to stay on until its provider's
    /// `sync_state`.
    stay_on: bool,
    /// The node of the provider that offers it.
    provider: Option<FwNode>,
}

struct Inner {
    name: CString,
    ops: Arc<dyn PowerDomainOps>,
    flags: u32,
    state: Mutex<State>,
}

/// Every domain there is, for [`power_off_unused`] and
/// [`of_genpd_sync_state`].
static DOMAINS: kestrel_core::sync::SpinLock<Vec<rust_alloc::sync::Weak<Inner>>> =
    kestrel_core::sync::SpinLock::new(Vec::new());

/// The domains alive now.
fn domains() -> Vec<GenericPmDomain> {
    let mut list = DOMAINS.lock();
    list.retain(|weak| weak.strong_count() > 0);
    list.iter()
        .filter_map(|weak| Some(GenericPmDomain(weak.upgrade()?)))
        .collect()
}

/// A power domain, Linux's `struct generic_pm_domain`.
#[derive(Clone)]
pub struct GenericPmDomain(Arc<Inner>);

static NEXT_VOTER: AtomicU64 = AtomicU64::new(1);

impl GenericPmDomain {
    /// A power domain, on or off as the hardware is now (`is_off`), Linux's
    /// `pm_genpd_init`.
    pub fn new(name: &str, ops: Arc<dyn PowerDomainOps>, is_off: bool) -> Result<GenericPmDomain> {
        Self::with_flags(name, ops, is_off, 0)
    }

    /// The same, with Linux's `genpd->flags` ([`flags`]).
    pub fn with_flags(
        name: &str,
        ops: Arc<dyn PowerDomainOps>,
        is_off: bool,
        flags: u32,
    ) -> Result<GenericPmDomain> {
        let domain = GenericPmDomain(Arc::new(Inner {
            name: CString::try_from_str(name)?,
            ops,
            flags,
            state: crate::sync::Mutex::__new(State {
                on: !is_off,
                users: 0,
                votes: Vec::new(),
                performance: 0,
                parents: Vec::new(),
                stay_on: !is_off,
                provider: None,
            }),
        }));
        DOMAINS.lock().push(Arc::downgrade(&domain.0));
        Ok(domain)
    }

    /// The domain's name.
    pub fn name(&self) -> &crate::str::CStr {
        &self.0.name
    }

    /// Whether it is on.
    pub fn is_on(&self) -> bool {
        self.0.state.lock().on
    }

    /// How many devices and subdomains need it on.
    pub fn users(&self) -> u32 {
        self.0.state.lock().users
    }

    /// The performance state it runs at.
    pub fn performance_state(&self) -> u32 {
        self.0.state.lock().performance
    }

    /// Make `child` a subdomain: it is powered on only inside this one,
    /// Linux's `pm_genpd_add_subdomain`. If the child is on, it counts as
    /// a user of this domain from now on.
    pub fn add_subdomain(&self, child: &GenericPmDomain) -> Result {
        if Arc::ptr_eq(&self.0, &child.0) {
            return Err(EINVAL);
        }
        let child_on = {
            let mut state = child.0.state.lock();
            state.parents.push(self.clone());
            state.on
        };
        if child_on {
            self.get()?;
        }
        Ok(())
    }

    /// Count a user and power the domain (and its parents) on if it is
    /// off.
    pub fn get(&self) -> Result {
        let mut state = self.0.state.lock();
        if !state.on {
            let parents = state.parents.clone();
            for (count, parent) in parents.iter().enumerate() {
                if let Err(error) = parent.get() {
                    for parent in &parents[..count] {
                        parent.put();
                    }
                    return Err(error);
                }
            }
            if let Err(error) = self.0.ops.power_on() {
                for parent in &parents {
                    parent.put();
                }
                return Err(error);
            }
            state.on = true;
        }
        state.users += 1;
        Ok(())
    }

    /// Drop a user, and power the domain off when it has none (unless it
    /// is to stay on).
    pub fn put(&self) {
        let mut state = self.0.state.lock();
        state.users = state.users.saturating_sub(1);
        self.power_off_locked(state);
    }

    /// Whether it stays on until its provider's `sync_state`.
    pub fn stays_on(&self) -> bool {
        self.0.state.lock().stay_on
    }

    /// Power the domain off if nothing needs it on, Linux's
    /// `genpd_power_off`: no users, not always on, not to stay on. Its
    /// parents lose it as a user. Whether it went off.
    fn power_off_locked(&self, mut state: crate::sync::MutexGuard<'_, State>) -> bool {
        if !state.on
            || state.users > 0
            || state.stay_on
            || self.0.flags & flags::GENPD_FLAG_ALWAYS_ON != 0
        {
            return false;
        }
        if self.0.ops.power_off().is_err() {
            return false;
        }
        state.on = false;
        let parents = state.parents.clone();
        drop(state);
        for parent in &parents {
            parent.put();
        }
        true
    }

    /// Record `voter`'s performance vote and run at the highest vote.
    fn vote(&self, voter: u64, performance: u32) -> Result {
        let mut state = self.0.state.lock();
        state.votes.retain(|(id, _)| *id != voter);
        if performance > 0 {
            state.votes.push((voter, performance));
        }
        let wanted = state.votes.iter().map(|(_, vote)| *vote).max().unwrap_or(0);
        if wanted != state.performance {
            self.0.ops.set_performance_state(wanted)?;
            state.performance = wanted;
        }
        Ok(())
    }
}

/// Hands out domains for a device tree node's `#power-domain-cells`
/// arguments.
pub trait PmDomainProvider: Send + Sync + 'static {
    /// The domain for `args`.
    fn get(&self, args: &[u64]) -> Result<GenericPmDomain>;
}

/// One domain (`#power-domain-cells = <0>`), Linux's
/// `of_genpd_add_provider_simple`.
pub struct Simple(pub GenericPmDomain);

impl PmDomainProvider for Simple {
    fn get(&self, _args: &[u64]) -> Result<GenericPmDomain> {
        Ok(self.0.clone())
    }
}

/// Domains numbered by their one argument, Linux's
/// `of_genpd_add_provider_onecell`.
pub struct OneCell(pub Vec<Option<GenericPmDomain>>);

impl PmDomainProvider for OneCell {
    fn get(&self, args: &[u64]) -> Result<GenericPmDomain> {
        let index = *args.first().ok_or(EINVAL)? as usize;
        self.0.get(index).cloned().flatten().ok_or(EINVAL)
    }
}

type Providers = Vec<(Arc<str>, Arc<dyn PmDomainProvider>)>;

static PROVIDERS: kestrel_core::sync::SpinLock<Providers> =
    kestrel_core::sync::SpinLock::new(Vec::new());

/// Offer `provider`'s domains for `node`.
pub fn add_provider(node: &FwNode, provider: Arc<dyn PmDomainProvider>) {
    let mut providers = PROVIDERS.lock();
    providers.retain(|(path, _)| &**path != node.path());
    providers.push((Arc::from(node.path()), provider));
}

/// Offer one domain for `node`, Linux's `of_genpd_add_provider_simple`.
/// Unless the provider's driver has a `sync_state` of its own, the
/// domain's `stay_on` ends at the provider's ([`of_genpd_sync_state`]).
pub fn add_provider_simple(node: &FwNode, domain: GenericPmDomain) {
    domain.0.state.lock().provider = Some(node.clone());
    add_provider(node, Arc::new(Simple(domain)));
    set_sync_state(node);
}

/// Offer numbered domains for `node`, Linux's
/// `of_genpd_add_provider_onecell`; `sync_state` as for
/// [`add_provider_simple`].
pub fn add_provider_onecell(node: &FwNode, domains: Vec<Option<GenericPmDomain>>) {
    for domain in domains.iter().flatten() {
        domain.0.state.lock().provider = Some(node.clone());
    }
    add_provider(node, Arc::new(OneCell(domains)));
    set_sync_state(node);
}

/// Linux's `dev_set_drv_sync_state(dev, genpd_sync_state)`: refused, and
/// so left alone, when the provider's driver has its own.
fn set_sync_state(node: &FwNode) {
    let provider = node.clone();
    let _ = crate::driver::sync_state::set(node, Arc::new(move || of_genpd_sync_state(&provider)));
}

/// Stop offering domains for `node`.
pub fn del_provider(node: &FwNode) {
    PROVIDERS.lock().retain(|(path, _)| &**path != node.path());
    crate::driver::sync_state::clear(node);
}

/// The domains of the provider at `node` need not stay on any more: each
/// is powered off if nobody is in it. Linux's `of_genpd_sync_state`, a
/// provider's `sync_state`.
pub fn of_genpd_sync_state(node: &FwNode) {
    for domain in domains() {
        let mut state = domain.0.state.lock();
        if state.provider.as_ref() == Some(node) {
            state.stay_on = false;
            domain.power_off_locked(state);
        }
    }
}

/// Power off the domains that are on with nobody in them, late in boot:
/// Linux's `genpd_power_off_unused`. Those to stay on until their
/// provider's `sync_state`, and those always on, stay. With `ignore`
/// (Linux's `pd_ignore_unused` on the command line) nothing is touched.
/// The names of the domains powered off.
pub fn power_off_unused(ignore: bool) -> Vec<CString> {
    if ignore {
        crate::pr_warn!("Not disabling unused power domains\n");
        return Vec::new();
    }
    crate::pr_info!("Disabling unused power domains\n");
    let mut names = Vec::new();
    for domain in domains() {
        let state = domain.0.state.lock();
        if domain.power_off_locked(state) {
            names.push(domain.0.name.clone());
        }
    }
    names
}

/// Entry `index` of `node`'s `power-domains`: `EPROBE_DEFER` while its
/// provider has not come, `ENOENT` past the last.
pub fn of_get(node: &FwNode, index: u32) -> Result<GenericPmDomain> {
    let reference = node.property_get_reference_args(
        c"power-domains",
        NArgs::Prop(c"#power-domain-cells"),
        index,
    )?;
    let provider = PROVIDERS
        .lock()
        .iter()
        .find(|(path, _)| **path == *reference.fwnode().path())
        .map(|(_, provider)| provider.clone())
        .ok_or(EPROBE_DEFER)?;
    provider.get(reference.as_slice())
}

/// How many entries `node`'s `power-domains` has.
pub fn count(node: &FwNode) -> usize {
    (0..)
        .take_while(|&index| {
            node.property_get_reference_args(
                c"power-domains",
                NArgs::Prop(c"#power-domain-cells"),
                index,
            )
            .is_ok()
        })
        .count()
}

/// A device in a power domain, which is on while this lives. Linux's
/// attached `dev->pm_domain`.
pub struct Attached {
    domain: GenericPmDomain,
    voter: u64,
    /// The device, when the bus attached it and it is in [`BY_DEVICE`].
    device: Option<usize>,
}

/// The devices the bus attached, by the address of their shared state:
/// the domain and the voter of each, for [`set_performance_state`].
static BY_DEVICE: kestrel_core::sync::SpinLock<Vec<(usize, GenericPmDomain, u64)>> =
    kestrel_core::sync::SpinLock::new(Vec::new());

fn device_key(dev: &Device) -> usize {
    Arc::as_ptr(dev.inner_arc()) as usize
}

/// Vote for performance state `state` of the power domain the bus
/// attached `dev` to (Linux's `dev_pm_genpd_set_performance_state`):
/// `ENODEV` if it attached none.
pub fn set_performance_state(dev: &Device, state: u32) -> Result {
    let key = device_key(dev);
    let found = BY_DEVICE
        .lock()
        .iter()
        .find(|(device, _, _)| *device == key)
        .map(|(_, domain, voter)| (domain.clone(), *voter));
    let (domain, voter) = found.ok_or(ENODEV)?;
    domain.vote(voter, state)
}

impl Attached {
    /// Put `dev` in its node's `power-domains` entry `index` and power it
    /// on (Linux's `dev_pm_domain_attach_by_id`).
    pub fn by_index(dev: &Device, index: u32) -> Result<Attached> {
        let node = dev.fwnode().ok_or(EINVAL)?;
        let domain = of_get(node, index)?;
        domain.get()?;
        Ok(Attached {
            domain,
            voter: NEXT_VOTER.fetch_add(1, Ordering::Relaxed),
            device: None,
        })
    }

    /// The domain.
    pub fn domain(&self) -> &GenericPmDomain {
        &self.domain
    }

    /// Vote for performance state `state` of the domain, Linux's
    /// `dev_pm_genpd_set_performance_state`.
    pub fn set_performance_state(&self, state: u32) -> Result {
        self.domain.vote(self.voter, state)
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if let Some(key) = self.device {
            BY_DEVICE.lock().retain(|(device, _, _)| *device != key);
        }
        let _ = self.domain.vote(self.voter, 0);
        self.domain.put();
    }
}

/// What the bus does before probe, Linux's `dev_pm_domain_attach`: a
/// device whose node names exactly one power domain is put in it. Devices
/// with several attach them themselves ([`Attached::by_index`]).
pub fn attach(dev: &Device) -> Result<Option<Attached>> {
    match dev.fwnode() {
        Some(node) if count(node) == 1 => {
            let mut attached = Attached::by_index(dev, 0)?;
            let key = device_key(dev);
            attached.device = Some(key);
            BY_DEVICE
                .lock()
                .push((key, attached.domain.clone(), attached.voter));
            Ok(Some(attached))
        }
        _ => Ok(None),
    }
}

/// Offer the PSCI power domains of `root`'s tree (`/psci`'s children
/// with `#power-domain-cells`), as Linux's PSCI CPU idle domain driver
/// does. They hold CPUs and their cluster, which Kestrel never powers
/// down (it idles with WFI), so they are always on. Returns how many.
pub fn register_psci_domains(root: &FwNode) -> usize {
    let mut count = 0;
    for psci in root.children().filter(|node| {
        node.node().is_compatible("arm,psci-1.0") || node.node().is_compatible("arm,psci-0.2")
    }) {
        for child in psci.children() {
            if child.node().property("#power-domain-cells").is_none() {
                continue;
            }
            let name = child.node().name();
            if let Ok(domain) = GenericPmDomain::with_flags(
                name,
                Arc::new(AlwaysOn),
                false,
                flags::GENPD_FLAG_ALWAYS_ON,
            ) {
                add_provider_simple(&child, domain);
                count += 1;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicU32;

    use rust_alloc::string::{String, ToString};

    use super::*;

    #[derive(Default)]
    struct Counting {
        on: AtomicU32,
        off: AtomicU32,
        performance: AtomicU32,
    }

    impl PowerDomainOps for Counting {
        fn power_on(&self) -> Result {
            self.on.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn power_off(&self) -> Result {
            self.off.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn set_performance_state(&self, state: u32) -> Result {
            self.performance.store(state, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn domains_count_users_and_follow_their_parents() {
        let parent_ops = Arc::new(Counting::default());
        let child_ops = Arc::new(Counting::default());
        let parent = GenericPmDomain::new("cx", parent_ops.clone(), true).unwrap();
        let child = GenericPmDomain::new("ufs_gdsc", child_ops.clone(), true).unwrap();
        parent.add_subdomain(&child).unwrap();
        assert!(!parent.is_on() && !child.is_on());

        child.get().unwrap();
        child.get().unwrap();
        assert!(parent.is_on() && child.is_on());
        assert_eq!((parent.users(), child.users()), (1, 2));
        child.put();
        assert!(child.is_on());
        child.put();
        assert!(!child.is_on() && !parent.is_on());
        assert_eq!(parent_ops.off.load(Ordering::Acquire), 1);

        // Votes: the highest wins, and leaving takes a vote away.
        parent.vote(1, 3).unwrap();
        parent.vote(2, 5).unwrap();
        assert_eq!(parent_ops.performance.load(Ordering::Acquire), 5);
        parent.vote(2, 0).unwrap();
        assert_eq!(parent.performance_state(), 3);
    }

    #[test]
    fn domains_left_on_stay_on_until_their_providers_sync_state() {
        let mut tree = crate::testing::FdtBuilder::new();
        tree.begin("");
        tree.begin("pd-test-provider");
        tree.cells("#power-domain-cells", &[1]);
        tree.cells("phandle", &[1]);
        tree.end();
        // A device in the child domain that no driver binds: the
        // provider's sync_state waits for it.
        tree.begin("pd-test-consumer");
        tree.strings("compatible", &["test,pd-nobody"]);
        tree.cells("power-domains", &[1, 1]);
        tree.end();
        tree.end();
        let fdt = tree.finish();
        let provider = FwNode::root(fdt)
            .unwrap()
            .get_child_by_name(c"pd-test-provider")
            .map(|node| (*node).clone())
            .unwrap();
        let bus: &'static crate::platform::Bus =
            rust_alloc::boxed::Box::leak(rust_alloc::boxed::Box::new(crate::platform::Bus::new()));
        bus.populate(fdt);
        crate::driver::sync_state::resume();

        // A parent the boot loader left on, with a child also on and one
        // off; an always-on domain; and an unused domain without provider.
        let parent_ops = Arc::new(Counting::default());
        let child_ops = Arc::new(Counting::default());
        let parent = GenericPmDomain::new("pd_test_parent", parent_ops.clone(), false).unwrap();
        let child = GenericPmDomain::new("pd_test_child", child_ops.clone(), false).unwrap();
        let off = GenericPmDomain::new("pd_test_off", Arc::new(Counting::default()), true).unwrap();
        let always_ops = Arc::new(Counting::default());
        let always = GenericPmDomain::with_flags(
            "pd_test_always",
            always_ops.clone(),
            false,
            flags::GENPD_FLAG_ALWAYS_ON,
        )
        .unwrap();
        parent.add_subdomain(&child).unwrap();
        assert!(parent.stays_on() && child.stays_on() && !off.stays_on());
        add_provider_onecell(
            &provider,
            [Some(parent.clone()), Some(child.clone()), Some(off.clone())].to_vec(),
        );

        // Users come and go; nothing goes off before sync_state.
        child.get().unwrap();
        child.put();
        assert!(child.is_on());
        let ours = |names: Vec<CString>| -> Vec<String> {
            names
                .iter()
                .map(|name| name.to_str().unwrap().to_string())
                .filter(|name| name.starts_with("pd_test"))
                .collect()
        };
        assert!(ours(power_off_unused(true)).is_empty());
        assert!(ours(power_off_unused(false)).is_empty());
        assert!(parent.is_on() && child.is_on() && always.is_on());

        assert!(!crate::driver::sync_state::is_synced(&provider));
        // The provider's sync_state: the child goes off, and so the parent.
        of_genpd_sync_state(&provider);
        assert!(!child.is_on() && !parent.is_on());
        assert_eq!(child_ops.off.load(Ordering::Acquire), 1);
        assert_eq!(parent_ops.off.load(Ordering::Acquire), 1);
        assert!(always.is_on());

        // Without a provider's sync_state, a domain left on stays: Linux's
        // stay_on. One made off and then used and left goes off at once.
        off.get().unwrap();
        off.put();
        assert!(!off.is_on());
        assert!(ours(power_off_unused(false)).is_empty());
        assert!(always.is_on() && always_ops.off.load(Ordering::Acquire) == 0);
        del_provider(&provider);
    }
}
