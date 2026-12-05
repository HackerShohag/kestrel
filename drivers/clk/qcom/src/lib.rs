// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm clock drivers, translated from Linux 7.3.5's
//! `drivers/clk/qcom` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod clk_alpha_pll;
pub mod clk_branch;
pub mod clk_rcg2;
pub mod clk_rpmh;
pub mod common;
pub mod gcc_sdm845;
pub mod gdsc;
pub mod reset;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&clk_rpmh::THIS_MODULE, &gcc_sdm845::THIS_MODULE];

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kernel::clk::{Clk, Hertz, fixed};
    use kernel::device::property::FwNode;
    use kernel::platform::Bus;
    use kestrel_qcom_soc::testing::{cmd_db_image, fake_rsc, rsc_tree, sent};

    #[test]
    fn the_crystal_is_voted_through_rpmh() {
        let _rsc = fake_rsc();
        // BCMs carry their unit (kHz) in their aux data.
        let bcm_aux = [1000u32.to_le_bytes(), [8, 0, 0, 0]].concat();
        let db = cmd_db_image(&[
            ("xo.lvl", 0x30000, &[]),
            ("IP0", 0x50000, &bcm_aux),
            ("CE0", 0x50010, &bcm_aux),
        ]);
        kestrel_qcom_soc::cmd_db::cmd_db_install(Arc::from(db)).unwrap();

        let tree = rsc_tree(|tree| {
            tree.begin("clock-controller");
            tree.strings("compatible", &["qcom,sdm845-rpmh-clk"]);
            tree.cells("#clock-cells", &[1]);
            tree.cells("clocks", &[2]);
            tree.strings("clock-names", &["xo"]);
            tree.cells("phandle", &[3]);
            tree.end();
        });
        let root = FwNode::root(tree).unwrap();
        assert_eq!(fixed::register_all(&root), 1);
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.populate(tree);
        kestrel_qcom_soc::rpmh_rsc::THIS_MODULE.init_on(bus);
        crate::clk_rpmh::THIS_MODULE.init_on(bus);
        assert!(
            bus.devices()
                .iter()
                .any(|(name, _, driver)| name.to_str() == Ok("clock-controller")
                    && *driver == Some("clk-rpmh"))
        );

        let tcxo = Clk::from_hw(&kernel::clk::provider::lookup("bi_tcxo").unwrap());
        assert_eq!(tcxo.rate(), Hertz::from_khz(19_200));
        let before = sent().len();
        tcxo.prepare_enable().unwrap();
        // The active vote goes out at once; sleep and wake are cached.
        assert_eq!(&sent()[before..], &[(0, 0x30000, 3)]);
        tcxo.disable_unprepare();
        assert_eq!(&sent()[before + 1..], &[(0, 0x30000, 0)]);

        // The always-on peer keeps the resource on while it votes.
        let ao = Clk::from_hw(&kernel::clk::provider::lookup("bi_tcxo_ao").unwrap());
        ao.prepare_enable().unwrap();
        tcxo.prepare_enable().unwrap();
        let after = sent().len();
        ao.disable_unprepare();
        assert_eq!(
            sent().len(),
            after,
            "the plain clock still votes active: nothing to send"
        );

        // A bus clock manager votes its rate in units.
        let ipa = Clk::from_hw(&kernel::clk::provider::lookup("ipa").unwrap());
        ipa.prepare().unwrap();
        ipa.set_rate(Hertz::from_mhz(3)).unwrap();
        assert_eq!(ipa.rate(), Hertz::from_mhz(3));
        let last = *sent().last().unwrap();
        assert_eq!((last.1, last.2), (0x50000, 1 << 30 | 1 << 29 | 3));
    }
}
