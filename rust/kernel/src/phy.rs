// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! PHYs: the analog front ends of serial links (UFS, PCIe, USB).
//!
//! Linux's Rust crate has no PHY API yet; this one is Kestrel's, shaped
//! like Linux's generic PHY framework (`drivers/phy/phy-core.c`) so that
//! providers translate directly: a provider implements [`PhyOps`]
//! (Linux's `struct phy_ops`), makes a [`Phy`] (`phy_create`) and offers
//! it for its device tree node ([`add_provider`],
//! `of_phy_provider_register` with `of_phy_simple_xlate`). A consumer
//! gets it by its node's `phys` and `phy-names` ([`Phy::get`],
//! `phy_get`); a PHY whose provider has not come makes the consumer wait
//! (`EPROBE_DEFER`).
//!
//! As in Linux, initialisation and power are counted: [`Phy::init`] and
//! [`Phy::power_on`] call the provider the first time, [`Phy::exit`] and
//! [`Phy::power_off`] the last time.

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::{FwNode, NArgs};
use crate::error::{EINVAL, ENODEV, ENOENT, EPROBE_DEFER, Result};
use crate::str::CStr;
use crate::sync::Mutex;

/// What a link is to run as, Linux's `enum phy_mode` (the modes Kestrel's
/// PHYs use).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyMode {
    Invalid,
    /// UFS high speed, rate series A.
    UfsHsA,
    /// UFS high speed, rate series B.
    UfsHsB,
    /// USB, as the host.
    UsbHost,
    /// USB, as a device.
    UsbDevice,
}

/// What a PHY does, Linux's `struct phy_ops`. Every operation is
/// optional.
pub trait PhyOps: Send + Sync + 'static {
    /// Prepare the PHY (the first [`Phy::init`]).
    fn init(&self) -> Result {
        Ok(())
    }
    /// Undo [`PhyOps::init`] (the last [`Phy::exit`]).
    fn exit(&self) -> Result {
        Ok(())
    }
    /// Power the PHY on (the first [`Phy::power_on`]).
    fn power_on(&self) -> Result {
        Ok(())
    }
    /// Power it off (the last [`Phy::power_off`]).
    fn power_off(&self) -> Result {
        Ok(())
    }
    /// Run as `mode`; `submode` is mode-specific (the UFS gear).
    fn set_mode(&self, mode: PhyMode, submode: u32) -> Result {
        let _ = (mode, submode);
        Ok(())
    }
    /// Tune the PHY for the mode set.
    fn calibrate(&self) -> Result {
        Ok(())
    }
}

struct State {
    init_count: u32,
    power_count: u32,
    mode: PhyMode,
}

struct PhyCore {
    ops: Arc<dyn PhyOps>,
    state: Mutex<State>,
}

/// A PHY, Linux's `struct phy`. Clones are the same PHY.
#[derive(Clone)]
pub struct Phy(Arc<PhyCore>);

type Providers = Vec<(Arc<str>, Phy)>;

static PROVIDERS: kestrel_core::sync::SpinLock<Providers> =
    kestrel_core::sync::SpinLock::new(Vec::new());

/// Offer `phy` for `node`, whose `#phy-cells` is 0 (Linux's
/// `of_phy_provider_register` with `of_phy_simple_xlate`).
pub fn add_provider(node: &FwNode, phy: Phy) {
    let mut providers = PROVIDERS.lock();
    providers.retain(|(path, _)| &**path != node.path());
    providers.push((Arc::from(node.path()), phy));
}

/// Stop offering the PHY of `node`. Consumers that hold it keep it; its
/// provider's operations should fail once the provider is unbound.
pub fn del_provider(node: &FwNode) {
    PROVIDERS.lock().retain(|(path, _)| &**path != node.path());
}

impl Phy {
    /// A PHY that runs `ops` (Linux's `phy_create`).
    pub fn new(ops: Arc<dyn PhyOps>) -> Phy {
        Phy(Arc::new(PhyCore {
            ops,
            state: Mutex::__new(State {
                init_count: 0,
                power_count: 0,
                mode: PhyMode::Invalid,
            }),
        }))
    }

    /// The PHY of `dev` called `name` in `phy-names` (Linux's `phy_get`).
    /// `ENODEV` if it has none of that name, `EPROBE_DEFER` while its
    /// provider has not come.
    pub fn get(dev: &Device, name: &CStr) -> Result<Phy> {
        let node = dev.fwnode().ok_or(ENODEV)?;
        Phy::of_get(node, name)
    }

    /// The PHY of `node` called `name` (Linux's `of_phy_get`).
    pub fn of_get(node: &FwNode, name: &CStr) -> Result<Phy> {
        let index = node
            .property_match_string(c"phy-names", name)
            .map_err(|_| ENODEV)?;
        let reference = node
            .property_get_reference_args(c"phys", NArgs::Prop(c"#phy-cells"), index as u32)
            .map_err(|error| if error == ENOENT { ENODEV } else { error })?;
        if !reference.as_slice().is_empty() {
            // Only `#phy-cells = <0>` providers exist so far.
            return Err(EINVAL);
        }
        PROVIDERS
            .lock()
            .iter()
            .find(|(path, _)| **path == *reference.fwnode().path())
            .map(|(_, phy)| phy.clone())
            .ok_or(EPROBE_DEFER)
    }

    /// The PHY, if the device has one called `name` (Linux's
    /// `phy_optional_get`).
    pub fn get_optional(dev: &Device, name: &CStr) -> Result<Option<Phy>> {
        match Phy::get(dev, name) {
            Ok(phy) => Ok(Some(phy)),
            Err(error) if error == ENODEV => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Linux's `phy_init`.
    pub fn init(&self) -> Result {
        let mut state = self.0.state.lock();
        if state.init_count == 0 {
            self.0.ops.init()?;
        }
        state.init_count += 1;
        Ok(())
    }

    /// Linux's `phy_exit`.
    pub fn exit(&self) -> Result {
        let mut state = self.0.state.lock();
        if state.init_count == 0 {
            return Ok(());
        }
        if state.init_count == 1 {
            self.0.ops.exit()?;
        }
        state.init_count -= 1;
        Ok(())
    }

    /// Linux's `phy_power_on`.
    pub fn power_on(&self) -> Result {
        let mut state = self.0.state.lock();
        if state.power_count == 0 {
            self.0.ops.power_on()?;
        }
        state.power_count += 1;
        Ok(())
    }

    /// Linux's `phy_power_off`.
    pub fn power_off(&self) -> Result {
        let mut state = self.0.state.lock();
        if state.power_count == 0 {
            return Ok(());
        }
        if state.power_count == 1 {
            self.0.ops.power_off()?;
        }
        state.power_count -= 1;
        Ok(())
    }

    /// Linux's `phy_set_mode_ext`.
    pub fn set_mode(&self, mode: PhyMode, submode: u32) -> Result {
        let mut state = self.0.state.lock();
        self.0.ops.set_mode(mode, submode)?;
        state.mode = mode;
        Ok(())
    }

    /// Linux's `phy_calibrate`.
    pub fn calibrate(&self) -> Result {
        let _state = self.0.state.lock();
        self.0.ops.calibrate()
    }

    /// How many times it is powered on (Linux's `phy->power_count`).
    pub fn power_count(&self) -> u32 {
        self.0.state.lock().power_count
    }

    /// How many times it is initialised (Linux's `phy->init_count`).
    pub fn init_count(&self) -> u32 {
        self.0.state.lock().init_count
    }

    /// The mode last set (Linux's `phy_get_mode`).
    pub fn mode(&self) -> PhyMode {
        self.0.state.lock().mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SpinLock;
    use rust_alloc::string::String;
    use rust_alloc::vec;

    /// Records the operations it is asked to do.
    struct Recorder(SpinLock<Vec<String>>);

    impl PhyOps for Recorder {
        fn init(&self) -> Result {
            self.0.lock().push("init".into());
            Ok(())
        }
        fn exit(&self) -> Result {
            self.0.lock().push("exit".into());
            Ok(())
        }
        fn power_on(&self) -> Result {
            self.0.lock().push("on".into());
            Ok(())
        }
        fn power_off(&self) -> Result {
            self.0.lock().push("off".into());
            Ok(())
        }
        fn set_mode(&self, mode: PhyMode, submode: u32) -> Result {
            if submode == 0 {
                return Err(EINVAL);
            }
            self.0
                .lock()
                .push(rust_alloc::format!("mode {mode:?} {submode}"));
            Ok(())
        }
        fn calibrate(&self) -> Result {
            self.0.lock().push("calibrate".into());
            Ok(())
        }
    }

    #[test]
    fn consumers_find_their_phy_and_share_its_counts() {
        let mut tree = crate::testing::FdtBuilder::new();
        tree.begin("");
        tree.begin("phy");
        tree.cells("#phy-cells", &[0]);
        tree.cells("phandle", &[3]);
        tree.end();
        tree.begin("ufs");
        tree.cells("phys", &[3]);
        tree.strings("phy-names", &["ufsphy"]);
        tree.end();
        tree.end();
        let root = FwNode::root(tree.finish()).unwrap();
        let phy_node = (*root.get_child_by_name(c"phy").unwrap()).clone();
        let ufs = (*root.get_child_by_name(c"ufs").unwrap()).clone();
        assert_eq!(Phy::of_get(&ufs, c"ufsphy").err(), Some(EPROBE_DEFER));
        assert_eq!(Phy::of_get(&ufs, c"other").err(), Some(ENODEV));

        let recorder = Arc::new(Recorder(SpinLock::__new(Vec::new())));
        add_provider(&phy_node, Phy::new(recorder.clone()));
        let phy = Phy::of_get(&ufs, c"ufsphy").unwrap();
        let again = Phy::of_get(&ufs, c"ufsphy").unwrap();
        phy.init().unwrap();
        again.init().unwrap();
        phy.power_on().unwrap();
        again.power_on().unwrap();
        assert_eq!(phy.power_count(), 2);
        assert_eq!(phy.set_mode(PhyMode::UfsHsB, 0), Err(EINVAL));
        assert_eq!(phy.mode(), PhyMode::Invalid);
        phy.set_mode(PhyMode::UfsHsB, 2).unwrap();
        assert_eq!(again.mode(), PhyMode::UfsHsB);
        phy.calibrate().unwrap();
        again.power_off().unwrap();
        phy.power_off().unwrap();
        // One too many changes nothing.
        phy.power_off().unwrap();
        phy.exit().unwrap();
        again.exit().unwrap();
        assert_eq!(
            *recorder.0.lock(),
            vec!["init", "on", "mode UfsHsB 2", "calibrate", "off", "exit"]
        );
        del_provider(&phy_node);
        assert_eq!(Phy::of_get(&ufs, c"ufsphy").err(), Some(EPROBE_DEFER));
    }
}
