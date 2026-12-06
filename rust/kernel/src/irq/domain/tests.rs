// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::format;
use rust_alloc::string::String;

use super::*;
use crate::device::Core;
use crate::error::Error;
use crate::init::PinInit;
use crate::irq::{self, IrqReturn};
use crate::of;
use crate::platform::{self, Adapter, Bus};
use crate::testing::FdtBuilder;

static LOG: SpinLock<Vec<String>> = SpinLock::new(Vec::new());

fn take() -> Vec<String> {
    core::mem::take(&mut *LOG.lock())
}

/// A controller that records what it is asked.
struct Chip;

impl IrqChip for Chip {
    fn irq_mask(&self, hwirq: u32) {
        LOG.lock().push(format!("mask {hwirq}"));
    }
    fn irq_unmask(&self, hwirq: u32) {
        LOG.lock().push(format!("unmask {hwirq}"));
    }
    fn irq_ack(&self, hwirq: u32) {
        LOG.lock().push(format!("ack {hwirq}"));
    }
    fn irq_set_type(&self, hwirq: u32, flow_type: u32) -> Result {
        LOG.lock().push(format!("type {hwirq} {flow_type}"));
        Ok(())
    }
    fn irq_request_resources(&self, hwirq: u32) -> Result {
        LOG.lock().push(format!("request {hwirq}"));
        Ok(())
    }
    fn irq_release_resources(&self, hwirq: u32) {
        LOG.lock().push(format!("release {hwirq}"));
    }
}

struct Controller;

crate::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,domain-intc"), ())]
);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        let node = pdev.as_ref().fwnode().ok_or(EINVAL)?;
        add_linear(node, 16, Arc::new(Chip), Xlate::TwoCell)
    }
}

static FIRED: AtomicU32 = AtomicU32::new(0);

struct Count;

impl irq::Handler for Count {
    fn handle(&self) -> IrqReturn {
        FIRED.fetch_add(1, Ordering::AcqRel);
        LOG.lock().push(String::from("handler"));
        IrqReturn::Handled
    }
}

struct Consumer;

crate::of_device_table!(
    CONSUMER_TABLE,
    (),
    [(of::DeviceId::new(c"test,domain-consumer"), ())]
);

impl platform::Driver for Consumer {
    type IdInfo = ();
    type Data<'bound> = irq::Registration<'bound, Count>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONSUMER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<irq::Registration<'bound, Count>, Error> + 'bound {
        pdev.request_irq_by_index(irq::Flags::TRIGGER_NONE, 0, c"test", Count)
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("domain-intc");
static CONSUMER: Adapter<Consumer> = Adapter::new("domain-consumer");

#[test]
fn a_controller_behind_another_hands_out_its_interrupts() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("domain-intc");
    tree.strings("compatible", &["test,domain-intc"]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[2]);
    tree.cells("phandle", &[7]);
    tree.end();
    tree.begin("level-device");
    tree.strings("compatible", &["test,domain-consumer"]);
    tree.cells("interrupt-parent", &[7]);
    tree.cells("interrupts", &[5, IRQ_TYPE_LEVEL_HIGH]);
    tree.end();
    tree.begin("edge-device");
    tree.strings("compatible", &["test,domain-consumer"]);
    tree.cells("interrupts-extended", &[7, 6, IRQ_TYPE_EDGE_RISING]);
    tree.end();
    tree.end();
    let tree = tree.finish();

    let bus: &'static Bus = rust_alloc::boxed::Box::leak(rust_alloc::boxed::Box::new(Bus::new()));
    bus.populate(tree);
    let bound = |driver: &str| {
        bus.devices()
            .iter()
            .filter(|(_, _, bound)| *bound == Some(driver))
            .count()
    };
    // The devices wait for their controller's domain.
    bus.register(&CONSUMER);
    assert_eq!(bound("domain-consumer"), 0);
    bus.register(&CONTROLLER);
    assert_eq!(bound("domain-consumer"), 2);
    assert_eq!(
        take(),
        [
            "request 5",
            "type 5 4",
            "unmask 5",
            "request 6",
            "type 6 1",
            "unmask 6"
        ]
    );

    let root = FwNode::root(tree).unwrap();
    let domain = find_host(&root.get_child_by_name(c"domain-intc").unwrap()).unwrap();
    // Level: masked and acknowledged, handled, unmasked.
    assert!(domain.handle(5));
    assert_eq!(take(), ["mask 5", "ack 5", "handler", "unmask 5"]);
    // Edge: acknowledged only.
    assert!(domain.handle(6));
    assert_eq!(take(), ["ack 6", "handler"]);
    assert_eq!(FIRED.load(Ordering::Acquire), 2);
    // An interrupt nobody mapped is not handled.
    assert!(!domain.handle(9));
    assert_eq!(take(), [] as [&str; 0]);

    // Unbinding frees the interrupt.
    assert!(bus.unbind(c"level-device"));
    assert_eq!(take(), ["mask 5", "release 5"]);
    // If it fires again it is masked, and no handler runs.
    assert!(!domain.handle(5));
    assert_eq!(take(), ["mask 5", "ack 5"]);
    assert_eq!(FIRED.load(Ordering::Acquire), 2);
}

/// A controller whose interrupt numbers encode where they come from, as
/// Qualcomm's PMIC arbiter's do: `<slave peripheral irq type>`.
struct Encoded;

impl IrqChip for Encoded {
    fn irq_mask(&self, _hwirq: u32) {}
    fn irq_unmask(&self, _hwirq: u32) {}
    fn irq_set_type(&self, _hwirq: u32, _flow_type: u32) -> Result {
        Ok(())
    }
    fn irq_domain_translate(&self, specifier: &[u32]) -> Result<(u32, u32)> {
        match specifier {
            [sid, per, irq, flow_type] if *sid < 16 && *per < 256 && *irq < 8 => {
                Ok((sid << 24 | per << 16 | irq << 13, *flow_type))
            }
            _ => Err(EINVAL),
        }
    }
}

#[test]
fn a_tree_domain_takes_sparse_numbers_its_chip_translates() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("tree-intc");
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[4]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let node = root.get_child_by_name(c"tree-intc").unwrap();

    let registration = add_tree(&node, Arc::new(Encoded), Xlate::Chip).unwrap();
    let domain = registration.domain().clone();
    let Ok(Source::Virtual(virq)) = of_map(&node, &[2, 0x08, 0, 0x13]) else {
        panic!("not mapped");
    };
    let hwirq = 2 << 24 | 0x08 << 16;
    assert_eq!(domain.find_mapping(hwirq), Some(virq));
    // The trigger keeps only its sense bits; the same interrupt maps to
    // the same number.
    assert_eq!(desc(virq).unwrap().flow_type.load(Ordering::Relaxed), 3);
    assert!(matches!(of_map(&node, &[2, 0x08, 0, 3]), Ok(Source::Virtual(v)) if v == virq));
    // The chip refuses what it cannot encode.
    assert!(of_map(&node, &[2, 0x08, 8, 3]).is_err());
    assert!(of_map(&node, &[2, 0x08, 0]).is_err());

    // Dropping the registration removes the domain and its mappings.
    drop(registration);
    assert!(find_host(&node).is_none());
    assert!(desc(virq).is_none());
    assert_eq!(domain.find_mapping(hwirq), None);
}
