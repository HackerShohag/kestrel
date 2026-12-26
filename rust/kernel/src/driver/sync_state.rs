// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Linux's `sync_state`: a supplier (a power-domain provider, a clock
//! controller) is told once every device that uses it has a driver, so
//! that it may drop what the boot loader left on for those devices.
//!
//! Who uses a supplier is read from the device tree, as Linux's
//! fw_devlink reads it: an available node whose `clocks`,
//! `power-domains`, `*-supply`, `required-opps`, ... refer to the
//! supplier's node or to a node inside it. A consumer stands for its own
//! device, or the nearest ancestor that is one; a node with no device
//! above it never becomes one and does not count, nor does one that
//! stands for the supplier's own device. As with Linux's
//! default (`fw_devlink.sync_state=strict`), a consumer that never gets a
//! driver holds the supplier's `sync_state` back for good.
//!
//! As in Linux, sync states wait for the drivers built in to have had
//! their chance: nothing is called before [`resume`] (Linux resumes them
//! in a late initcall). From then on every bind checks again.

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::collections::BTreeMap;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::FwNode;
use crate::error::{EBUSY, Result};
use crate::str::CString;

/// What a supplier does once all its consumers are bound.
pub type Hook = Arc<dyn Fn() + Send + Sync>;

struct Supplier {
    node: FwNode,
    hook: Hook,
    /// Its consumers' nodes, read from the tree at the first check after
    /// [`resume`].
    consumers: Option<Vec<FwNode>>,
    done: bool,
}

static SUPPLIERS: crate::sync::SpinLock<Vec<Supplier>> = crate::sync::SpinLock::__new(Vec::new());
static RESUMED: AtomicBool = AtomicBool::new(false);

/// Have `hook` called once every consumer of `supplier` is bound: the
/// driver's `sync_state`, or Linux's `dev_set_drv_sync_state`. `EBUSY` if
/// the supplier has one already.
pub fn set(supplier: &FwNode, hook: Hook) -> Result {
    {
        let mut suppliers = SUPPLIERS.lock();
        if suppliers.iter().any(|entry| entry.node == *supplier) {
            return Err(EBUSY);
        }
        suppliers.push(Supplier {
            node: supplier.clone(),
            hook,
            consumers: None,
            done: false,
        });
    }
    check();
    Ok(())
}

/// Forget `supplier`'s hook (its driver went away).
pub fn clear(supplier: &FwNode) {
    SUPPLIERS.lock().retain(|entry| entry.node != *supplier);
}

/// Whether `supplier`'s hook has been called.
pub fn is_synced(supplier: &FwNode) -> bool {
    SUPPLIERS
        .lock()
        .iter()
        .any(|entry| entry.node == *supplier && entry.done)
}

/// Let sync states happen, once the drivers built in have probed, and
/// call those that are due. For every supplier still waiting, says for
/// which device, as Linux does.
pub fn resume() {
    RESUMED.store(true, Ordering::Release);
    check();
    for (supplier, consumer) in pending() {
        crate::print::print(
            crate::print::Level::Info,
            "sync_state",
            format_args!(
                "{}: sync_state() pending due to {}\n",
                supplier.path(),
                crate::fmt::Adapter(&consumer)
            ),
        );
    }
}

/// The suppliers still waiting, each with the first of its consumers'
/// devices that has no driver.
pub fn pending() -> Vec<(FwNode, CString)> {
    let waiting: Vec<(FwNode, Vec<FwNode>)> = SUPPLIERS
        .lock()
        .iter()
        .filter(|entry| !entry.done)
        .filter_map(|entry| Some((entry.node.clone(), entry.consumers.clone()?)))
        .collect();
    waiting
        .into_iter()
        .filter_map(|(supplier, consumers)| {
            let unbound = consumer_devices(&supplier, &consumers).find(|(_, _, bound)| !bound)?;
            Some((supplier, unbound.1))
        })
        .collect()
}

/// Call the hooks of the suppliers whose consumers are all bound. The
/// bus calls it after binding.
pub(crate) fn check() {
    if !RESUMED.load(Ordering::Acquire) {
        return;
    }
    // Read the consumers of the suppliers that have none yet, unlocked.
    let unread: Vec<FwNode> = SUPPLIERS
        .lock()
        .iter()
        .filter(|entry| entry.consumers.is_none())
        .map(|entry| entry.node.clone())
        .collect();
    if !unread.is_empty() {
        let found = consumers_of(&unread);
        let mut suppliers = SUPPLIERS.lock();
        for (node, consumers) in unread.iter().zip(found) {
            if let Some(entry) = suppliers.iter_mut().find(|entry| entry.node == *node) {
                entry.consumers.get_or_insert(consumers);
            }
        }
    }
    let waiting: Vec<(FwNode, Vec<FwNode>)> = SUPPLIERS
        .lock()
        .iter()
        .filter(|entry| !entry.done)
        .filter_map(|entry| Some((entry.node.clone(), entry.consumers.clone()?)))
        .collect();
    let mut due = Vec::new();
    for (supplier, consumers) in waiting {
        let all_bound = consumer_devices(&supplier, &consumers).all(|(_, _, bound)| bound);
        if all_bound {
            let mut suppliers = SUPPLIERS.lock();
            if let Some(entry) = suppliers
                .iter_mut()
                .find(|entry| entry.node == supplier && !entry.done)
            {
                entry.done = true;
                due.push(entry.hook.clone());
            }
        }
    }
    // The hooks run with no lock held.
    for hook in due {
        hook();
    }
}

/// The device `node` stands for, its own or its nearest ancestor's: its
/// node, its name and whether a driver is bound to it.
fn device_for(node: &FwNode) -> Option<(FwNode, CString, bool)> {
    let mut at = Some(node.clone());
    while let Some(node) = at {
        if let Some((name, bound)) = super::bus::device_of_node(&node) {
            return Some((node, name, bound));
        }
        at = node.parent();
    }
    None
}

/// The devices `consumers` stand for, except the supplier's own.
fn consumer_devices<'a>(
    supplier: &FwNode,
    consumers: &'a [FwNode],
) -> impl Iterator<Item = (FwNode, CString, bool)> + 'a {
    let own = device_for(supplier).map(|(node, _, _)| node);
    consumers
        .iter()
        .filter_map(device_for)
        .filter(move |(node, _, _)| Some(node) != own.as_ref())
}

/// Whether the node at `path` is the node at `ancestor` or inside it.
fn within(path: &str, ancestor: &str) -> bool {
    path == ancestor
        || ancestor == "/"
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The property of the node referred to that says how many arguments
/// follow its phandle in `property`, for the references fw_devlink
/// follows that carry arguments.
fn cells_property(property: &str) -> Option<&'static str> {
    Some(match property {
        "clocks" => "#clock-cells",
        "power-domains" => "#power-domain-cells",
        "interconnects" => "#interconnect-cells",
        "resets" => "#reset-cells",
        "phys" => "#phy-cells",
        "iommus" => "#iommu-cells",
        "mboxes" => "#mbox-cells",
        "dmas" => "#dma-cells",
        "io-channels" => "#io-channel-cells",
        "pwms" => "#pwm-cells",
        "hwlocks" => "#hwlock-cells",
        "interrupts-extended" => "#interrupt-cells",
        "nr-gpios" => return None,
        name if name == "gpios" || name.ends_with("-gpios") || name.ends_with("-gpio") => {
            "#gpio-cells"
        }
        _ => return None,
    })
}

/// Whether `property` is a list of plain phandles fw_devlink follows.
fn is_phandle_list(property: &str) -> bool {
    property.ends_with("-supply")
        || matches!(property, "required-opps" | "nvmem-cells" | "wakeup-parent")
        || property
            .strip_prefix("pinctrl-")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
}

/// The nodes referred to by `property` (its value `value`).
fn references(property: &str, value: &[u8], phandles: &BTreeMap<u32, FwNode>) -> Vec<FwNode> {
    let cells: Vec<u32> = value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|cell| u32::from_be_bytes(*cell))
        .collect();
    let mut found = Vec::new();
    if let Some(count_property) = cells_property(property) {
        let mut at = 0;
        while at < cells.len() {
            if cells[at] == 0 {
                // An empty entry.
                at += 1;
                continue;
            }
            let Some(target) = phandles.get(&cells[at]) else {
                break;
            };
            let Some(count) = target.node().u32(count_property) else {
                break;
            };
            found.push(target.clone());
            at += 1 + count as usize;
        }
    } else if is_phandle_list(property) {
        found.extend(
            cells
                .iter()
                .filter_map(|phandle| phandles.get(phandle).cloned()),
        );
    }
    found
}

/// For each of `suppliers`, the available nodes that refer to it, or to a
/// node inside it, from outside it. The suppliers may be of several trees
/// (tests make their own).
fn consumers_of(suppliers: &[FwNode]) -> Vec<Vec<FwNode>> {
    let mut consumers = suppliers.iter().map(|_| Vec::new()).collect::<Vec<_>>();
    let roots: Vec<Option<FwNode>> = suppliers
        .iter()
        .map(|node| FwNode::root(node.tree()))
        .collect();
    for (index, root) in roots.iter().enumerate() {
        // Each tree is read once.
        if let Some(root) = root
            && !roots[..index].contains(&Some(root.clone()))
        {
            consumers_in(root, suppliers, &roots, &mut consumers);
        }
    }
    consumers
}

/// [`consumers_of`] for the suppliers of the tree under `root`; `roots` has
/// the root of each supplier's.
fn consumers_in(
    root: &FwNode,
    suppliers: &[FwNode],
    roots: &[Option<FwNode>],
    consumers: &mut [Vec<FwNode>],
) {
    let mut nodes = Vec::new();
    collect(root, &mut nodes);
    let phandles: BTreeMap<u32, FwNode> = nodes
        .iter()
        .filter_map(|(node, _)| {
            let phandle = node
                .node()
                .u32("phandle")
                .or_else(|| node.node().u32("linux,phandle"))?;
            Some((phandle, node.clone()))
        })
        .collect();
    for (node, available) in &nodes {
        if !available {
            continue;
        }
        for (property, value) in node.node().properties() {
            for target in references(property, value, &phandles) {
                for (index, supplier) in suppliers.iter().enumerate() {
                    let uses = roots[index].as_ref() == Some(root)
                        && within(target.path(), supplier.path())
                        && !within(node.path(), supplier.path())
                        && !within(supplier.path(), node.path());
                    if uses && !consumers[index].contains(node) {
                        consumers[index].push(node.clone());
                    }
                }
            }
        }
    }
}

/// Every node under `node`, and whether it and its ancestors are all
/// available (`status` absent or `okay`).
fn collect(node: &FwNode, nodes: &mut Vec<(FwNode, bool)>) {
    fn walk(node: &FwNode, available: bool, nodes: &mut Vec<(FwNode, bool)>) {
        let available = available && node.is_available();
        nodes.push((node.clone(), available));
        for child in node.children() {
            walk(&child, available, nodes);
        }
    }
    walk(node, true, nodes);
}

#[cfg(test)]
mod tests;
