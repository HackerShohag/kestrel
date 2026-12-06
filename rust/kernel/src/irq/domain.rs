// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt domains, Linux's `irqdomain`: interrupt controllers behind
//! another one, such as a GPIO controller whose pins' interrupts all
//! arrive on one interrupt of the GIC.
//!
//! A controller's driver registers a domain for its device tree node with
//! an [`IrqChip`], the operations on one of its interrupts (`hwirq`). A
//! device whose `interrupts` name the controller gets a virtual interrupt
//! number for each when its driver asks for it, and requests it like any
//! other. The controller's own interrupt handler finds which of its
//! interrupts are pending and calls [`IrqDomain::handle`] for each, as
//! Linux's chained handlers call `generic_handle_domain_irq`.
//!
//! The flow is Linux's: a level-triggered interrupt is masked and
//! acknowledged when it fires and unmasked once its handler has run
//! (`handle_level_irq`); an edge-triggered one is only acknowledged
//! (`handle_edge_irq`). Hierarchical domains (a wakeup parent such as
//! Qualcomm's PDC) are not supported.
//!
//! A linear domain ([`add_linear`]) numbers its interrupts from 0; a tree
//! domain ([`add_tree`]) takes any number, for controllers whose
//! interrupt numbers encode where the interrupt comes from (Qualcomm's
//! PMIC arbiter puts the slave, peripheral and channel in them). Both
//! keep their mappings in a sorted map, as Linux's tree domains do.

use core::sync::atomic::{AtomicU32, Ordering};
use core::task::Waker;

use kestrel_core::sync::SpinLock;
use rust_alloc::collections::BTreeMap;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::Source;
use crate::device::property::FwNode;
use crate::error::{EBUSY, EINVAL, EPROBE_DEFER, Result};

/// No trigger given.
pub const IRQ_TYPE_NONE: u32 = 0;
/// Rising edge.
pub const IRQ_TYPE_EDGE_RISING: u32 = 1;
/// Falling edge.
pub const IRQ_TYPE_EDGE_FALLING: u32 = 2;
/// Both edges.
pub const IRQ_TYPE_EDGE_BOTH: u32 = IRQ_TYPE_EDGE_RISING | IRQ_TYPE_EDGE_FALLING;
/// High level.
pub const IRQ_TYPE_LEVEL_HIGH: u32 = 4;
/// Low level.
pub const IRQ_TYPE_LEVEL_LOW: u32 = 8;
/// Either level.
pub const IRQ_TYPE_LEVEL_MASK: u32 = IRQ_TYPE_LEVEL_LOW | IRQ_TYPE_LEVEL_HIGH;
/// The trigger bits.
pub const IRQ_TYPE_SENSE_MASK: u32 = 0xf;

/// The first virtual interrupt number, above every number of the GIC.
pub const VIRQ_BASE: u32 = 0x0100_0000;

/// How an interrupt is handled once it fires, by its trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Masked and acknowledged, then unmasked after its handler.
    Level,
    /// Acknowledged only.
    Edge,
}

impl Flow {
    /// The flow a trigger needs.
    pub fn of(flow_type: u32) -> Flow {
        if flow_type & IRQ_TYPE_LEVEL_MASK != 0 {
            Flow::Level
        } else {
            Flow::Edge
        }
    }
}

/// The operations on one interrupt of a controller, Linux's
/// `struct irq_chip`. They may be called from the controller's interrupt
/// handler and must not sleep.
pub trait IrqChip: Send + Sync + 'static {
    /// Stop the interrupt from firing.
    fn irq_mask(&self, hwirq: u32);
    /// Let it fire again.
    fn irq_unmask(&self, hwirq: u32);
    /// Acknowledge it (clear its pending status).
    fn irq_ack(&self, _hwirq: u32) {}
    /// Set its trigger (`IRQ_TYPE_*`).
    fn irq_set_type(&self, hwirq: u32, flow_type: u32) -> Result;
    /// Start it, once requested.
    fn irq_enable(&self, hwirq: u32) {
        self.irq_unmask(hwirq)
    }
    /// Stop it, once freed.
    fn irq_disable(&self, hwirq: u32) {
        self.irq_mask(hwirq)
    }
    /// Claim what the interrupt needs before it is requested (a GPIO
    /// controller locks the pin as an input).
    fn irq_request_resources(&self, _hwirq: u32) -> Result {
        Ok(())
    }
    /// Give back what [`irq_request_resources`](IrqChip::irq_request_resources) took.
    fn irq_release_resources(&self, _hwirq: u32) {}
    /// Read an interrupt specifier into the interrupt number and its
    /// trigger, for a domain registered with [`Xlate::Chip`]: Linux's
    /// `irq_domain_ops.translate`.
    fn irq_domain_translate(&self, _specifier: &[u32]) -> Result<(u32, u32)> {
        Err(EINVAL)
    }
}

/// How a domain reads an interrupt specifier, Linux's
/// `irq_domain_xlate_onecell` and `irq_domain_xlate_twocell`, or the
/// controller's own `translate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Xlate {
    /// `<hwirq>`.
    OneCell,
    /// `<hwirq type>`.
    TwoCell,
    /// [`IrqChip::irq_domain_translate`].
    Chip,
}

impl Xlate {
    fn translate(self, chip: &dyn IrqChip, specifier: &[u32]) -> Result<(u32, u32)> {
        match (self, specifier) {
            (Xlate::Chip, _) => chip
                .irq_domain_translate(specifier)
                .map(|(hwirq, flow_type)| (hwirq, flow_type & IRQ_TYPE_SENSE_MASK)),
            (Xlate::OneCell, [hwirq, ..]) => Ok((*hwirq, IRQ_TYPE_NONE)),
            (Xlate::TwoCell, [hwirq, flow_type, ..]) => {
                Ok((*hwirq, flow_type & IRQ_TYPE_SENSE_MASK))
            }
            _ => Err(EINVAL),
        }
    }
}

/// An interrupt controller's interrupts, Linux's `struct irq_domain`.
pub struct IrqDomain {
    node: FwNode,
    /// The interrupt numbers are below this.
    size: u32,
    chip: Arc<dyn IrqChip>,
    xlate: Xlate,
    /// The virtual number of each mapped interrupt.
    map: SpinLock<BTreeMap<u32, u32>>,
}

/// What the virtual interrupt's flow and its handler's task share.
struct VirqState {
    flow: Flow,
    /// Requested by a handler.
    claimed: bool,
    /// Fired and not yet taken by the handler's task.
    pending: u64,
    /// Masked by the level flow, to unmask once the handler has run.
    masked_by_flow: bool,
    waker: Option<Waker>,
}

/// A mapped interrupt, Linux's `struct irq_desc`.
pub(crate) struct VirqDesc {
    /// Its number; only the host's simulated interrupts need it.
    #[cfg_attr(target_os = "none", allow(dead_code))]
    virq: u32,
    hwirq: u32,
    chip: Arc<dyn IrqChip>,
    /// The trigger the firmware gave.
    flow_type: AtomicU32,
    state: SpinLock<VirqState>,
}

/// The registered domains.
static DOMAINS: SpinLock<Vec<Arc<IrqDomain>>> = SpinLock::new(Vec::new());

/// The mapped interrupts, by virtual number from [`VIRQ_BASE`]. A slot is
/// never reused, so a stale number finds nothing rather than another
/// interrupt.
static DESCS: SpinLock<Vec<Option<Arc<VirqDesc>>>> = SpinLock::new(Vec::new());

fn desc(virq: u32) -> Option<Arc<VirqDesc>> {
    let index = virq.checked_sub(VIRQ_BASE)? as usize;
    DESCS.lock().get(index).cloned().flatten()
}

impl IrqDomain {
    /// The domain's node.
    pub fn node(&self) -> &FwNode {
        &self.node
    }

    /// The virtual number of `hwirq`, if it is mapped
    /// (`irq_find_mapping`).
    pub fn find_mapping(&self, hwirq: u32) -> Option<u32> {
        self.map.lock().get(&hwirq).copied()
    }

    /// Map `hwirq` to a virtual number, or give the one it has, Linux's
    /// `irq_create_mapping`. `flow_type` is the trigger it gets when it is
    /// requested without one.
    pub fn create_mapping(&self, hwirq: u32, flow_type: u32) -> Result<u32> {
        if hwirq >= self.size {
            return Err(EINVAL);
        }
        let mut map = self.map.lock();
        if let Some(&virq) = map.get(&hwirq) {
            if flow_type != IRQ_TYPE_NONE
                && let Some(desc) = desc(virq)
            {
                desc.flow_type.store(flow_type, Ordering::Relaxed);
            }
            return Ok(virq);
        }
        let mut descs = DESCS.lock();
        let virq = VIRQ_BASE + descs.len() as u32;
        descs.push(Some(Arc::new(VirqDesc {
            virq,
            hwirq,
            chip: self.chip.clone(),
            flow_type: AtomicU32::new(flow_type),
            state: SpinLock::new(VirqState {
                flow: Flow::of(flow_type),
                claimed: false,
                pending: 0,
                masked_by_flow: false,
                waker: None,
            }),
        })));
        map.insert(hwirq, virq);
        Ok(virq)
    }

    /// Handle interrupt `hwirq`, which fired: Linux's
    /// `generic_handle_domain_irq`, for the controller's own handler.
    /// False if nobody requested it (it is masked).
    pub fn handle(&self, hwirq: u32) -> bool {
        let Some(desc) = self.find_mapping(hwirq).and_then(desc) else {
            return false;
        };
        let claimed = desc.state.lock().claimed;
        if !claimed {
            desc.chip.irq_mask(hwirq);
            desc.chip.irq_ack(hwirq);
            return false;
        }
        let flow = desc.state.lock().flow;
        match flow {
            Flow::Level => {
                desc.chip.irq_mask(hwirq);
                desc.chip.irq_ack(hwirq);
            }
            Flow::Edge => desc.chip.irq_ack(hwirq),
        }
        desc.deliver(flow == Flow::Level);
        true
    }
}

impl VirqDesc {
    /// Note the interrupt for the handler's task and wake it.
    fn deliver(&self, masked: bool) {
        let waker = {
            let mut state = self.state.lock();
            state.pending += 1;
            state.masked_by_flow |= masked;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        // Host tests have no task: the handler runs now.
        #[cfg(not(target_os = "none"))]
        if super::fake::raise(self.virq) {
            self.state.lock().pending = 0;
            self.handled();
        }
    }

    /// The handler has run: unmask what the level flow masked.
    fn handled(&self) {
        let unmask = {
            let mut state = self.state.lock();
            core::mem::take(&mut state.masked_by_flow) && state.claimed
        };
        if unmask {
            self.chip.irq_unmask(self.hwirq);
        }
    }

    /// Request the interrupt: claim it, set its trigger (`flow_type`, or
    /// the firmware's when `IRQ_TYPE_NONE`) and start it.
    pub(crate) fn claim(virq: u32, flow_type: u32) -> Result<Arc<VirqDesc>> {
        let desc = desc(virq).ok_or(EINVAL)?;
        {
            let mut state = desc.state.lock();
            if state.claimed {
                return Err(EBUSY);
            }
            state.claimed = true;
        }
        let flow_type = match flow_type & IRQ_TYPE_SENSE_MASK {
            IRQ_TYPE_NONE => desc.flow_type.load(Ordering::Relaxed),
            flow_type => flow_type,
        };
        let started = desc.chip.irq_request_resources(desc.hwirq).and_then(|()| {
            if flow_type != IRQ_TYPE_NONE {
                desc.chip
                    .irq_set_type(desc.hwirq, flow_type)
                    .inspect_err(|_| desc.chip.irq_release_resources(desc.hwirq))?;
                desc.state.lock().flow = Flow::of(flow_type);
            }
            Ok(())
        });
        if let Err(error) = started {
            desc.state.lock().claimed = false;
            return Err(error);
        }
        desc.chip.irq_enable(desc.hwirq);
        Ok(desc)
    }

    /// Free the interrupt.
    pub(crate) fn release(&self) {
        self.chip.irq_disable(self.hwirq);
        self.chip.irq_release_resources(self.hwirq);
        let mut state = self.state.lock();
        state.claimed = false;
        state.pending = 0;
        state.masked_by_flow = false;
        state.waker = None;
    }

    /// The asynchronous wait of the handler's task: ready with the number
    /// of interrupts since the last call, or pending with the waker
    /// registered. Unmasks what the level flow masked first: the handler
    /// has dealt with the device by the time it waits again.
    #[cfg(target_os = "none")]
    pub(crate) fn poll_wait(&self, context: &mut core::task::Context<'_>) -> core::task::Poll<u64> {
        use core::task::Poll;
        let take = |state: &mut VirqState| match core::mem::take(&mut state.pending) {
            0 => None,
            count => Some(count),
        };
        if let Some(count) = take(&mut self.state.lock()) {
            return Poll::Ready(count);
        }
        self.handled();
        let mut state = self.state.lock();
        // An interrupt between the check above and here is seen now.
        if let Some(count) = take(&mut state) {
            return Poll::Ready(count);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

/// A registered domain; removed with its mappings when dropped.
pub struct Registration {
    domain: Arc<IrqDomain>,
}

impl Registration {
    /// The domain.
    pub fn domain(&self) -> &Arc<IrqDomain> {
        &self.domain
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        DOMAINS
            .lock()
            .retain(|domain| !Arc::ptr_eq(domain, &self.domain));
        let virqs: Vec<u32> = core::mem::take(&mut *self.domain.map.lock())
            .into_values()
            .collect();
        let mut descs = DESCS.lock();
        for virq in virqs {
            if let Some(slot) = descs.get_mut((virq - VIRQ_BASE) as usize) {
                *slot = None;
            }
        }
    }
}

/// Register a domain of `size` interrupts for controller `node`, Linux's
/// `irq_domain_add_linear` (`irq_domain_create_linear`).
pub fn add_linear(
    node: &FwNode,
    size: u32,
    chip: Arc<dyn IrqChip>,
    xlate: Xlate,
) -> Result<Registration> {
    add(node, size, chip, xlate)
}

/// Register a domain for controller `node` whose interrupts may have any
/// number, Linux's `irq_domain_create_tree`.
pub fn add_tree(node: &FwNode, chip: Arc<dyn IrqChip>, xlate: Xlate) -> Result<Registration> {
    add(node, u32::MAX, chip, xlate)
}

fn add(node: &FwNode, size: u32, chip: Arc<dyn IrqChip>, xlate: Xlate) -> Result<Registration> {
    let domain = Arc::new(IrqDomain {
        node: node.clone(),
        size,
        chip,
        xlate,
        map: SpinLock::new(BTreeMap::new()),
    });
    let mut domains = DOMAINS.lock();
    if domains.iter().any(|other| other.node.path() == node.path()) {
        return Err(EBUSY);
    }
    domains.push(domain.clone());
    Ok(Registration { domain })
}

/// The domain of controller `node`, if one is registered.
pub fn find_host(node: &FwNode) -> Option<Arc<IrqDomain>> {
    DOMAINS
        .lock()
        .iter()
        .find(|domain| domain.node.path() == node.path())
        .cloned()
}

/// The interrupt controller `node`'s interrupts go to, Linux's
/// `of_irq_find_parent`: its `interrupt-parent`, or else the nearest
/// ancestor with `#interrupt-cells`.
pub fn of_irq_find_parent(node: &FwNode) -> Option<FwNode> {
    crate::platform::interrupt_parent(node)
}

/// Map interrupt `specifier` of controller `controller` (a device's
/// `interrupts` entry), Linux's `irq_create_of_mapping`. `EPROBE_DEFER`
/// while the controller has no domain.
pub fn of_map(controller: &FwNode, specifier: &[u32]) -> Result<Source> {
    let domain = find_host(controller).ok_or(EPROBE_DEFER)?;
    let (hwirq, flow_type) = domain.xlate.translate(&*domain.chip, specifier)?;
    domain.create_mapping(hwirq, flow_type).map(Source::Virtual)
}

#[cfg(test)]
mod tests;
