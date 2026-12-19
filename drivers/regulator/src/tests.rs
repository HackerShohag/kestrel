// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use std::boxed::Box;
use std::sync::Arc;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::regulator::driver::{self, RegulatorConfig, RegulatorDesc, RegulatorOps};
use kernel::regulator::{Enabled, Regulator};
use kestrel_qcom_soc::testing::{cmd_db_image, fake_rsc, rsc_tree, sent, set_read};

/// The battery rail, a regulator that is simply on.
struct Vph;

impl RegulatorOps for Vph {
    fn enable(&self) -> Result {
        Ok(())
    }
    fn disable(&self) -> Result {
        Ok(())
    }
    fn is_enabled(&self) -> Result<bool> {
        Ok(true)
    }
}

/// A device with `vdd-supply`, which it keeps on while bound.
struct Consumer;

kernel::of_device_table!(
    CONSUMER_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,rpmh-consumer"), ())]
);

impl platform::Driver for Consumer {
    type IdInfo = ();
    type Data<'bound> = Regulator<Enabled>;
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&CONSUMER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Regulator<Enabled>, Error> + 'bound {
        Regulator::<Enabled>::get(pdev.as_ref(), c"vdd")
    }
}

static CONSUMER: Adapter<Consumer> = Adapter::new("rpmh-consumer");

const SMPA3: u32 = 0x40200;
const LDOA2: u32 = 0x40300;
const VSA1: u32 = 0x40400;
const BOBB1: u32 = 0x40500;
const VOLTAGE: u32 = 0;
const ENABLE: u32 = 4;
const MODE: u32 = 8;

#[test]
fn rpmh_regulators_vote_as_linux_does() {
    let _rsc = fake_rsc();
    let entries: [(&str, u32, &[u8]); 4] = [
        ("smpa3", SMPA3, &[]),
        ("ldoa2", LDOA2, &[]),
        ("vsa1", VSA1, &[]),
        ("bobb1", BOBB1, &[]),
    ];
    kestrel_qcom_soc::cmd_db::cmd_db_install(Arc::from(cmd_db_image(&entries))).unwrap();

    // What the boot loader left: smps3 on at 1.352 V in auto mode, bob
    // on at 3.312 V in auto mode, lvs1 on, ldo2 never voted.
    set_read(SMPA3 + VOLTAGE, 1352);
    set_read(SMPA3 + ENABLE, 1);
    set_read(SMPA3 + MODE, 6);
    set_read(LDOA2 + VOLTAGE, 0);
    set_read(LDOA2 + ENABLE, 0);
    set_read(VSA1 + ENABLE, 1);
    set_read(BOBB1 + VOLTAGE, 3312);
    set_read(BOBB1 + ENABLE, 1);
    set_read(BOBB1 + MODE, 2);

    let tree = rsc_tree(|tree| {
        tree.begin("vph-pwr");
        tree.cells("phandle", &[20]);
        tree.end();
        tree.begin("regulators-0");
        tree.strings("compatible", &["qcom,pm8998-rpmh-regulators"]);
        tree.strings("qcom,pmic-id", &["a"]);
        tree.cells("vdd-s3-supply", &[20]);
        tree.cells("vdd-l2-l8-l17-supply", &[20]);
        tree.cells("vin-lvs-1-2-supply", &[20]);
        tree.begin("smps3");
        tree.cells("regulator-min-microvolt", &[1_352_000]);
        tree.cells("regulator-max-microvolt", &[1_352_000]);
        tree.cells("phandle", &[30]);
        tree.end();
        tree.begin("ldo2");
        tree.cells("regulator-min-microvolt", &[1_200_000]);
        tree.cells("regulator-max-microvolt", &[1_200_000]);
        // RPMH_REGULATOR_MODE_HPM
        tree.cells("regulator-initial-mode", &[3]);
        tree.flag("regulator-always-on");
        tree.end();
        tree.begin("lvs1");
        tree.end();
        tree.begin("ldo3");
        tree.strings("status", &["disabled"]);
        tree.end();
        tree.end();
        tree.begin("regulators-1");
        tree.strings("compatible", &["qcom,pmi8998-rpmh-regulators"]);
        tree.strings("qcom,pmic-id", &["b"]);
        tree.cells("vdd-bob-supply", &[20]);
        tree.begin("bob");
        tree.cells("regulator-min-microvolt", &[3_312_000]);
        tree.cells("regulator-max-microvolt", &[3_600_000]);
        // RPMH_REGULATOR_MODE_AUTO
        tree.cells("regulator-initial-mode", &[2]);
        tree.flag("regulator-allow-bypass");
        tree.end();
        tree.end();
        tree.begin("consumer");
        tree.strings("compatible", &["test,rpmh-consumer"]);
        tree.cells("vdd-supply", &[30]);
        tree.end();
    });

    let rsc_node = (*FwNode::root(tree)
        .unwrap()
        .get_child_by_name(c"rsc@179c0000")
        .unwrap())
    .clone();
    let vph_node = (*rsc_node.get_child_by_name(c"vph-pwr").unwrap()).clone();
    let vph_desc = RegulatorDesc {
        n_voltages: 1,
        fixed_uv: 3_700_000,
        ..RegulatorDesc::new(CString::try_from_str("vph_pwr").unwrap())
    };
    let _vph = driver::register(
        vph_desc.clone(),
        Arc::new(Vph),
        RegulatorConfig {
            constraints: driver::of_get_regulator_init_data(&vph_node, &vph_desc),
            node: Some(vph_node),
            dev_node: None,
            ena_gpiod: None,
        },
    )
    .unwrap();

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CONSUMER);
    bus.populate(tree);
    kestrel_qcom_soc::rpmh_rsc::THIS_MODULE.init_on(bus);
    let before = sent().len();
    crate::qcom_rpmh_regulator::THIS_MODULE.init_on(bus);
    let bound = |driver: &str| {
        bus.devices()
            .iter()
            .filter(|(_, _, bound)| *bound == Some(driver))
            .count()
    };
    assert_eq!(bound("qcom-rpmh-regulator"), 2);
    assert_eq!(bound("rpmh-consumer"), 1);

    // Reads carry no data (the command's data register keeps what it had):
    // only their address is compared.
    let read = |addr| (addr, None);
    let write = |addr, data| (addr, Some(data));
    let expected = [
        // smps3: its voltage is read and within its constraints; the boot
        // loader's mode is read back.
        read(SMPA3 + VOLTAGE),
        read(SMPA3 + ENABLE),
        read(SMPA3 + MODE),
        // ldo2: never voted, so its 1.2 V is only cached, its initial mode
        // (HPM, 7) is sent, and its first enable vote carries the voltage,
        // in millivolts.
        read(LDOA2 + VOLTAGE),
        write(LDOA2 + MODE, 7),
        write(LDOA2 + VOLTAGE, 1200),
        write(LDOA2 + ENABLE, 1),
        read(LDOA2 + ENABLE),
        // lvs1: a switch, only its state is read.
        read(VSA1 + ENABLE),
        // bob: 3.312 V reads as the 3.328 V step above, which is in range;
        // auto mode (2) is sent, then read back.
        read(BOBB1 + VOLTAGE),
        write(BOBB1 + MODE, 2),
        read(BOBB1 + ENABLE),
        read(BOBB1 + MODE),
        // The consumer of smps3 enables it: the cached voltage goes first,
        // then the vote to stay on.
        write(SMPA3 + VOLTAGE, 1352),
        write(SMPA3 + ENABLE, 1),
    ];
    let votes: Vec<(u32, Option<u32>)> = sent()[before..]
        .iter()
        .zip(Iterator::chain(
            expected.iter(),
            core::iter::repeat(&(0, Some(0))),
        ))
        .map(|(&(_, addr, data), &(_, want))| (addr, want.map(|_| data)))
        .collect();
    assert_eq!(votes, expected);

    // Unbinding the consumer votes smps3 off; RPMh keeps it on as long as
    // another subsystem votes for it.
    let before = sent().len();
    assert!(bus.unbind(c"consumer"));
    let votes: Vec<(u32, u32)> = sent()[before..]
        .iter()
        .map(|&(_, addr, data)| (addr, data))
        .collect();
    assert_eq!(votes, [(SMPA3 + ENABLE, 0)]);
}
