// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use super::*;
use crate::alloc::flags::GFP_KERNEL;
use crate::cpumask::CpumaskVar;
use crate::testing::FdtBuilder;

/// Two clusters of two CPUs, as SDM845 numbers them.
fn tree() -> Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("cpus");
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    for id in [0x0u32, 0x100, 0x200, 0x300] {
        tree.begin(&rust_alloc::format!("cpu@{id:x}"));
        tree.strings("device_type", &["cpu"]);
        tree.cells("reg", &[0, id]);
        tree.end();
    }
    tree.begin("cpu-map");
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn cpus_find_their_nodes_by_hardware_id_and_masks_hold_them() {
    let _cpus = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // CPU 1 started before CPU 2's sibling: numbers follow start order.
    register_ids(tree(), &[0x0, 0x200, 0x100, 0x300]);
    let path = |cpu: u32| {
        let device = from_cpu(CpuId::from_u32(cpu).unwrap()).unwrap();
        assert_eq!(
            device.name().to_str(),
            Ok(rust_alloc::format!("cpu{cpu}").as_str())
        );
        rust_alloc::string::String::from(device.fwnode().unwrap().path())
    };
    assert_eq!(path(0), "/cpus/cpu@0");
    assert_eq!(path(1), "/cpus/cpu@200");
    assert_eq!(path(2), "/cpus/cpu@100");
    assert!(nr_cpu_ids() >= 4);
    assert_eq!(CpuId::from_i32(-1), None);
    assert_eq!(CpuId::from_u32(64), None);

    let mut mask = CpumaskVar::new_zero(GFP_KERNEL).unwrap();
    assert!(mask.empty());
    mask.set(CpuId::from_u32(3).unwrap());
    mask.set(CpuId::from_u32(1).unwrap());
    assert_eq!(mask.weight(), 2);
    assert!(mask.test(CpuId::from_u32(1).unwrap()));
    assert!(!mask.test(CpuId::from_u32(2).unwrap()));
    assert_eq!(mask.first().map(|cpu| cpu.as_u32()), Some(1));
    let copy = CpumaskVar::try_clone(&mask).unwrap();
    mask.clear(CpuId::from_u32(1).unwrap());
    assert_eq!(copy.weight(), 2);
    assert_eq!(mask.weight(), 1);
    mask.setall();
    assert!(mask.full());
    assert_eq!(mask.weight(), nr_cpu_ids());
}
