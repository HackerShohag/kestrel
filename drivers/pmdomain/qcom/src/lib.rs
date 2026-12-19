// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm power domain drivers, translated from Linux 7.3.5's
//! `drivers/pmdomain/qcom` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod rpmhpd;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&rpmhpd::THIS_MODULE];

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::sync::Arc;

    use kernel::device::Core;
    use kernel::platform::{self, Adapter, Bus};
    use kernel::prelude::*;
    use kestrel_qcom_soc::testing::{cmd_db_image, fake_rsc, rsc_tree, sent};

    struct InCx;

    kernel::of_device_table!(
        IN_CX_TABLE,
        (),
        [(kernel::of::DeviceId::new(c"test,in-cx"), ())]
    );

    impl platform::Driver for InCx {
        type IdInfo = ();
        type Data<'bound> = ();
        const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&IN_CX_TABLE);

        fn probe<'bound>(
            _pdev: &'bound platform::Device<Core<'_>>,
            _info: Option<&'bound ()>,
        ) -> impl PinInit<(), Error> + 'bound {
            Ok(())
        }
    }

    static IN_CX: Adapter<InCx> = Adapter::new("in-cx");

    struct LateCx;

    kernel::of_device_table!(
        LATE_CX_TABLE,
        (),
        [(kernel::of::DeviceId::new(c"test,late-cx"), ())]
    );

    impl platform::Driver for LateCx {
        type IdInfo = ();
        type Data<'bound> = ();
        const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&LATE_CX_TABLE);

        fn probe<'bound>(
            _pdev: &'bound platform::Device<Core<'_>>,
            _info: Option<&'bound ()>,
        ) -> impl PinInit<(), Error> + 'bound {
            Ok(())
        }
    }

    static LATE_CX: Adapter<LateCx> = Adapter::new("late-cx");

    #[test]
    fn a_device_in_cx_powers_mx_then_cx() {
        let _rsc = fake_rsc();
        // Retention, then seven levels.
        let levels: Vec<u8> = [16u16, 48, 64, 128, 192, 256, 320, 384]
            .iter()
            .flat_map(|l| l.to_le_bytes())
            .collect();
        let resources = [
            ("ebi.lvl", 0x30000),
            ("mx.lvl", 0x30010),
            ("cx.lvl", 0x30020),
            ("lmx.lvl", 0x30030),
            ("lcx.lvl", 0x30040),
            ("gfx.lvl", 0x30050),
            ("mss.lvl", 0x30060),
        ];
        let entries: Vec<(&str, u32, &[u8])> = resources
            .iter()
            .map(|&(id, addr)| (id, addr, &levels[..]))
            .collect();
        kestrel_qcom_soc::cmd_db::cmd_db_install(Arc::from(cmd_db_image(&entries))).unwrap();

        let tree = rsc_tree(|tree| {
            tree.begin("power-controller");
            tree.strings("compatible", &["qcom,sdm845-rpmhpd"]);
            tree.cells("#power-domain-cells", &[1]);
            tree.cells("phandle", &[5]);
            tree.end();
            // A device in CX (SDM845_CX is 3).
            tree.begin("consumer");
            tree.strings("compatible", &["test,in-cx"]);
            tree.cells("power-domains", &[5, 3]);
            tree.end();
            // Another, whose driver comes late.
            tree.begin("late");
            tree.strings("compatible", &["test,late-cx"]);
            tree.cells("power-domains", &[5, 3]);
            tree.end();
        });
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.register(&IN_CX);
        bus.populate(tree);
        let before = sent().len();
        kestrel_qcom_soc::rpmh_rsc::THIS_MODULE.init_on(bus);
        crate::rpmhpd::THIS_MODULE.init_on(bus);
        let bound = |driver: &str| {
            bus.devices()
                .iter()
                .any(|(_, _, bound)| *bound == Some(driver))
        };
        assert!(bound("qcom-rpmhpd"));
        assert!(
            bound("in-cx"),
            "the device waited for its domain and then bound"
        );

        // MX first, CX inside it: each at its highest corner (7) until
        // sync_state, active, wake and sleep.
        let votes: Vec<(u32, u32)> = sent()[before..]
            .iter()
            .map(|&(_, addr, data)| (addr, data))
            .collect();
        assert_eq!(
            votes,
            [(0x30010, 7), (0x30020, 7)],
            "only active votes are sent; wake and sleep are cached"
        );

        // Sync states wait for the late initcalls, and then for the late
        // consumer's driver.
        let node = bus
            .devices()
            .into_iter()
            .find(|(_, _, driver)| *driver == Some("qcom-rpmhpd"))
            .and_then(|(_, node, _)| node)
            .unwrap();
        kernel::driver::sync_state::resume();
        assert!(!kernel::driver::sync_state::is_synced(&node));
        let before = sent().len();
        bus.register(&LATE_CX);
        assert!(bound("late-cx"));
        assert!(kernel::driver::sync_state::is_synced(&node));

        // Then each domain drops to what is voted: CX and MX, which its
        // consumers keep on without a level, to the lowest level above
        // retention (1); the domains nobody uses to 0.
        let mut last = std::collections::BTreeMap::new();
        for &(_, addr, data) in &sent()[before..] {
            last.insert(addr, data);
        }
        assert_eq!(last.get(&0x30010), Some(&1), "{last:x?}");
        assert_eq!(last.get(&0x30020), Some(&1), "{last:x?}");
        for addr in [0x30000, 0x30050, 0x30060] {
            assert_eq!(last.get(&addr), Some(&0), "{addr:x}: {last:x?}");
        }

        // Unbinding the devices now powers both off.
        let before = sent().len();
        assert!(bus.unbind(c"consumer"));
        assert!(bus.unbind(c"late"));
        let mut last = std::collections::BTreeMap::new();
        for &(_, addr, data) in &sent()[before..] {
            last.insert(addr, data);
        }
        assert_eq!(last.get(&0x30020), Some(&0), "{last:x?}");
        assert_eq!(last.get(&0x30010), Some(&0), "{last:x?}");
    }
}
