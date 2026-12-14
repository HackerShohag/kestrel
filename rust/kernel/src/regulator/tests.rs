// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use rust_alloc::format;
use rust_alloc::string::String;

use super::driver::*;
use super::*;
use crate::device::DeviceInner;
use crate::testing::FdtBuilder;

/// A regulator that records what it is asked: an LDO from 1.2 V in
/// 8 mV steps, or a fixed one.
struct Fake {
    name: &'static str,
    log: &'static crate::sync::SpinLock<Vec<String>>,
    enabled: crate::sync::SpinLock<Option<bool>>,
    selector: crate::sync::SpinLock<Option<u32>>,
    mode: crate::sync::SpinLock<u32>,
}

impl Fake {
    fn new(name: &'static str, log: &'static crate::sync::SpinLock<Vec<String>>) -> Arc<Fake> {
        Arc::new(Fake {
            name,
            log,
            enabled: crate::sync::SpinLock::__new(None),
            selector: crate::sync::SpinLock::__new(None),
            mode: crate::sync::SpinLock::__new(0),
        })
    }

    fn note(&self, what: String) {
        self.log.lock().push(format!("{} {}", self.name, what));
    }
}

impl RegulatorOps for Fake {
    fn enable(&self) -> Result {
        *self.enabled.lock() = Some(true);
        self.note(String::from("on"));
        Ok(())
    }
    fn disable(&self) -> Result {
        *self.enabled.lock() = Some(false);
        self.note(String::from("off"));
        Ok(())
    }
    fn is_enabled(&self) -> Result<bool> {
        // Not known until first set, as RPMh's regulators.
        self.enabled.lock().ok_or(EINVAL)
    }
    fn set_voltage_sel(&self, selector: u32) -> Result {
        *self.selector.lock() = Some(selector);
        self.note(format!("sel {selector}"));
        Ok(())
    }
    fn get_voltage_sel(&self) -> Result<u32> {
        self.selector.lock().ok_or(ENOTRECOVERABLE)
    }
    fn set_mode(&self, mode: u32) -> Result {
        *self.mode.lock() = mode;
        self.note(format!("mode {mode}"));
        Ok(())
    }
    fn get_mode(&self) -> Result<u32> {
        Ok(*self.mode.lock())
    }
    fn get_optimum_mode(&self, _input_uv: i32, _output_uv: i32, load_ua: i32) -> Result<u32> {
        Ok(if load_ua >= 10_000 {
            REGULATOR_MODE_NORMAL
        } else {
            REGULATOR_MODE_IDLE
        })
    }
}

static LDO_RANGES: [LinearRange; 1] = [regulator_linear_range(1_200_000, 0, 255, 8_000)];

fn map_mode(mode: u32) -> u32 {
    match mode {
        1 => REGULATOR_MODE_NORMAL,
        2 => REGULATOR_MODE_IDLE,
        _ => REGULATOR_MODE_INVALID,
    }
}

fn ldo(name: &str) -> RegulatorDesc {
    RegulatorDesc {
        supply_name: Some(CString::try_from_str("vdd-l").unwrap()),
        n_voltages: 256,
        linear_ranges: &LDO_RANGES,
        of_map_mode: Some(map_mode),
        ..RegulatorDesc::new(CString::try_from_str(name).unwrap())
    }
}

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("regulator-test-vph");
    tree.strings("regulator-name", &["test_vph"]);
    tree.cells("regulator-min-microvolt", &[3_700_000]);
    tree.cells("regulator-max-microvolt", &[3_700_000]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("regulator-test-pmic");
    tree.cells("vdd-l-supply", &[1]);
    tree.begin("ldo1");
    tree.cells("regulator-min-microvolt", &[1_800_000]);
    tree.cells("regulator-max-microvolt", &[2_960_000]);
    tree.cells("regulator-initial-mode", &[1]);
    tree.cells("regulator-allowed-modes", &[1, 2]);
    tree.flag("regulator-allow-set-load");
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("ldo2");
    tree.cells("regulator-min-microvolt", &[1_200_000]);
    tree.cells("regulator-max-microvolt", &[1_200_000]);
    tree.flag("regulator-always-on");
    tree.cells("phandle", &[3]);
    tree.end();
    tree.begin("ldo3");
    tree.cells("phandle", &[4]);
    tree.end();
    tree.end();
    tree.begin("consumer-a");
    tree.cells("vcc-supply", &[2]);
    tree.end();
    tree.begin("consumer-b");
    tree.cells("vcc-supply", &[2]);
    tree.cells("vio-supply", &[4]);
    tree.end();
    tree.end();
    tree.finish()
}

fn device(root: &FwNode, name: &CStr) -> Device {
    let node = (*root.get_child_by_name(name).unwrap()).clone();
    Device::from_inner(DeviceInner::new(
        CString::try_from_str(name.to_str().unwrap()).unwrap(),
        Some(node),
    ))
}

#[test]
fn regulators_follow_their_constraints_supplies_and_consumers() {
    static LOG: crate::sync::SpinLock<Vec<String>> = crate::sync::SpinLock::__new(Vec::new());
    let take = || core::mem::take(&mut *LOG.lock());
    let root = FwNode::root(tree()).unwrap();
    let pmic = (*root.get_child_by_name(c"regulator-test-pmic").unwrap()).clone();
    let child = |name: &CStr| (*pmic.get_child_by_name(name).unwrap()).clone();
    let config = |node: FwNode, desc: &RegulatorDesc| RegulatorConfig {
        constraints: of_get_regulator_init_data(&node, desc),
        node: Some(node),
        dev_node: Some(pmic.clone()),
        ena_gpiod: None,
    };

    // An always-on regulator whose supply has not come: its constraints
    // wait, voltage too.
    let ldo2_desc = ldo("ldo2");
    let ldo2_ops = Fake::new("ldo2", &LOG);
    let _ldo2 = driver::register(
        ldo2_desc.clone(),
        ldo2_ops.clone(),
        config(child(c"ldo2"), &ldo2_desc),
    )
    .unwrap();
    assert_eq!(take(), [] as [&str; 0]);
    assert_eq!(*ldo2_ops.enabled.lock(), None);

    // The supply comes: ldo2 gets its voltage (it could not be read), its
    // supply is turned on for it, then ldo2 itself.
    let vph_node = (*root.get_child_by_name(c"regulator-test-vph").unwrap()).clone();
    let vph_desc = RegulatorDesc {
        n_voltages: 1,
        fixed_uv: 3_700_000,
        ..RegulatorDesc::new(CString::try_from_str("vph").unwrap())
    };
    let vph_ops = Fake::new("vph", &LOG);
    let vph = driver::register(
        vph_desc.clone(),
        vph_ops.clone(),
        RegulatorConfig {
            constraints: of_get_regulator_init_data(&vph_node, &vph_desc),
            node: Some(vph_node),
            dev_node: None,
            ena_gpiod: None,
        },
    )
    .unwrap();
    assert_eq!(vph.name().to_str(), Ok("test_vph"));
    assert_eq!(take(), ["vph sel 0", "ldo2 sel 0", "vph on", "ldo2 on"]);

    // A regulator with a range: unreadable, so it starts at its minimum,
    // in its initial mode.
    let ldo1_desc = ldo("ldo1");
    let ldo1_ops = Fake::new("ldo1", &LOG);
    let _ldo1 = driver::register(
        ldo1_desc.clone(),
        ldo1_ops.clone(),
        config(child(c"ldo1"), &ldo1_desc),
    )
    .unwrap();
    assert_eq!(take(), ["ldo1 sel 75", "ldo1 mode 2"]);

    // Two consumers: their voltage requests are combined.
    let a = Regulator::<Disabled>::get(&device(&root, c"consumer-a"), c"vcc").unwrap();
    let b = Regulator::<Disabled>::get(&device(&root, c"consumer-b"), c"vcc").unwrap();
    assert_eq!(a.get_voltage(), Ok(Voltage::from_microvolts(1_800_000)));
    a.set_voltage(
        Voltage::from_microvolts(2_000_000),
        Voltage::from_microvolts(2_500_000),
    )
    .unwrap();
    b.set_voltage(
        Voltage::from_microvolts(2_200_000),
        Voltage::from_microvolts(3_000_000),
    )
    .unwrap();
    assert_eq!(take(), ["ldo1 sel 100", "ldo1 sel 125"]);
    assert_eq!(b.get_voltage(), Ok(Voltage::from_microvolts(2_200_000)));
    // Outside the constraints.
    assert_eq!(
        a.set_voltage(
            Voltage::from_microvolts(3_100_000),
            Voltage::from_microvolts(3_300_000)
        ),
        Err(EINVAL)
    );

    // Loads choose the mode; enabling counts.
    a.set_load(20_000).unwrap();
    let a = a.try_into_enabled().map_err(|e| e.error).unwrap();
    assert_eq!(take(), ["ldo1 mode 2", "ldo1 on"]);
    b.set_load(100).unwrap();
    let b = b.try_into_enabled().map_err(|e| e.error).unwrap();
    // Already on; the mode is set again, as Linux does (drivers skip a
    // mode they are in).
    assert_eq!(take(), ["ldo1 mode 2"]);
    let a = a.try_into_disabled().map_err(|e| e.error).unwrap();
    assert_eq!(take(), ["ldo1 mode 4"], "only the light load is left");
    assert!(a.is_enabled());
    drop(b);
    assert_eq!(take(), ["ldo1 off", "ldo1 mode 4"]);
    assert!(!a.is_enabled());

    // A supply that never registered defers; one not named is a dummy.
    let b_dev = device(&root, c"consumer-b");
    assert_eq!(
        Regulator::<Disabled>::get(&b_dev, c"vio").err(),
        Some(EPROBE_DEFER)
    );
    let dummy = Regulator::<Enabled>::get(&b_dev, c"vmissing").unwrap();
    assert!(dummy.get_voltage().is_err());
    drop(dummy);

    // Unregistering the always-on regulator lets go of its supply.
    drop(_ldo2);
    assert_eq!(take(), ["vph off"]);
}

#[test]
fn late_cleanup_turns_off_what_is_on_and_unused() {
    static LOG: crate::sync::SpinLock<Vec<String>> = crate::sync::SpinLock::__new(Vec::new());
    let mut tree = FdtBuilder::new();
    tree.begin("");
    // On from boot, nobody uses it: turned off.
    tree.begin("lc-boot");
    tree.flag("regulator-boot-on");
    tree.end();
    tree.begin("lc-always");
    tree.flag("regulator-always-on");
    tree.end();
    // On from boot, and a consumer has it on.
    tree.begin("lc-used");
    tree.flag("regulator-boot-on");
    tree.cells("phandle", &[1]);
    tree.end();
    // Never voted: its state cannot be read, so it counts as off.
    tree.begin("lc-unknown");
    tree.end();
    tree.begin("lc-consumer");
    tree.cells("vcc-supply", &[1]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let names = ["lc-boot", "lc-always", "lc-used", "lc-unknown"];
    let registrations: Vec<Registration> = names
        .iter()
        .map(|name| {
            let node = (*root
                .get_child_by_name(&CString::try_from_str(name).unwrap())
                .unwrap())
            .clone();
            let desc = RegulatorDesc {
                n_voltages: 1,
                fixed_uv: 1_800_000,
                ..RegulatorDesc::new(CString::try_from_str(name).unwrap())
            };
            driver::register(
                desc.clone(),
                Fake::new(name, &LOG),
                RegulatorConfig {
                    constraints: of_get_regulator_init_data(&node, &desc),
                    node: Some(node),
                    dev_node: None,
                    ena_gpiod: None,
                },
            )
            .unwrap()
        })
        .collect();
    let consumer = device(&root, c"lc-consumer");
    let used = Regulator::<Enabled>::get(&consumer, c"vcc").unwrap();
    LOG.lock().clear();

    assert!(late_cleanup(true).is_empty());
    assert_eq!(*LOG.lock(), [] as [&str; 0]);

    let list: Vec<Arc<Rdev>> = registrations.iter().map(|r| r.0.clone()).collect();
    let disabled = late_cleanup_of(&list);
    assert_eq!(disabled.len(), 1);
    assert_eq!(disabled[0].to_str(), Ok("lc-boot"));
    assert_eq!(*LOG.lock(), ["lc-boot off"]);

    // The consumer lets go: the regulator is off, and a second cleanup
    // finds nothing on.
    drop(used);
    assert_eq!(*LOG.lock(), ["lc-boot off", "lc-used off"]);
    assert!(late_cleanup_of(&list).is_empty());
}
