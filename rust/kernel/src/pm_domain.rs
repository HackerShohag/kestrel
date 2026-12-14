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
//! in it, or a subdomain of it, is attached. A domain that was on when
//! it was made stays on until its count first drops to zero (Linux turns
//! off unused domains late in boot; Kestrel does not yet).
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
}

struct Inner {
    name: CString,
    ops: Arc<dyn PowerDomainOps>,
    state: Mutex<State>,
}

/// A power domain, Linux's `struct generic_pm_domain`.
#[derive(Clone)]
pub struct GenericPmDomain(Arc<Inner>);

static NEXT_VOTER: AtomicU64 = AtomicU64::new(1);

impl GenericPmDomain {
    /// A power domain, on or off as the hardware is now (`is_off`), Linux's
    /// `pm_genpd_init`.
    pub fn new(name: &str, ops: Arc<dyn PowerDomainOps>, is_off: bool) -> Result<GenericPmDomain> {
        Ok(GenericPmDomain(Arc::new(Inner {
            name: CString::try_from_str(name)?,
            ops,
            state: crate::sync::Mutex::__new(State {
                on: !is_off,
                users: 0,
                votes: Vec::new(),
                performance: 0,
                parents: Vec::new(),
            }),
        })))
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

    /// Drop a user, and power the domain off when it has none.
    pub fn put(&self) {
        let mut state = self.0.state.lock();
        state.users = state.users.saturating_sub(1);
        if state.users == 0 && state.on {
            if self.0.ops.power_off().is_err() {
                return;
            }
            state.on = false;
            let parents = state.parents.clone();
            drop(state);
            for parent in &parents {
                parent.put();
            }
        }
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

/// Offer one domain for `node`.
pub fn add_provider_simple(node: &FwNode, domain: GenericPmDomain) {
    add_provider(node, Arc::new(Simple(domain)));
}

/// Offer numbered domains for `node`.
pub fn add_provider_onecell(node: &FwNode, domains: Vec<Option<GenericPmDomain>>) {
    add_provider(node, Arc::new(OneCell(domains)));
}

/// Stop offering domains for `node`.
pub fn del_provider(node: &FwNode) {
    PROVIDERS.lock().retain(|(path, _)| &**path != node.path());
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
            if let Ok(domain) = GenericPmDomain::new(name, Arc::new(AlwaysOn), false) {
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

        // A domain on at birth stays on until its users drop to none.
        let on = GenericPmDomain::new("bootloader", Arc::new(Counting::default()), false).unwrap();
        assert!(on.is_on());
        on.get().unwrap();
        on.put();
        assert!(!on.is_on());
    }
}
