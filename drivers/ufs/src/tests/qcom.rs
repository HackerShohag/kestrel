// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the Qualcomm variant's hooks, on the simulated
//! controller with Qualcomm's version register, a PHY that records what
//! it is asked to do and drives its reset through the host's reset
//! controller, and a clock controller's reset for the host.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use std::boxed::Box;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::io::fake::Region;
use kernel::pci::{self, DeviceId, Vendor};
use kernel::phy::{Phy, PhyMode, PhyOps};
use kernel::prelude::*;
use kernel::reset::{self, ResetControl, ResetOps};
use kernel::testing::FdtBuilder;
use kestrel_blk::{BLOCK_SIZE, Disk, genhd};
use kestrel_core::sync::SpinLock;

use super::{Controller, SERIAL, TestRegs, add_function, reg};
use crate::ufs_qcom::*;
use crate::ufshcd::{Hba, Regs};
use crate::ufshci::*;

const QCOM_FUNCTION: u8 = 6;
const QCOM_DEVICE_ID: u16 = 0x00fd;

/// What happened, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    CoreReset(bool),
    Phy(String),
    /// The PHY's reset line, as the host's CFG1 shows it, around the
    /// PHY's programming.
    PhyInReset(bool),
}

static LOG: SpinLock<Vec<Event>> = SpinLock::new(Vec::new());
/// The controller whose registers the PHY looks at.
static REGION: SpinLock<Option<Arc<Region>>> = SpinLock::new(None);
static NODES: SpinLock<Option<(FwNode, FwNode, FwNode)>> = SpinLock::new(None);

fn log(event: Event) {
    LOG.lock().push(event);
}

fn phy_in_reset() -> bool {
    let region = REGION.lock().clone().unwrap();
    reg(&region, REG_UFS_CFG1) & UFS_PHY_SOFT_RESET != 0
}

/// The clock controller's reset of the host.
struct Gcc;

impl ResetOps for Gcc {
    fn assert(&self, _id: u64) -> Result {
        log(Event::CoreReset(true));
        Ok(())
    }
    fn deassert(&self, _id: u64) -> Result {
        log(Event::CoreReset(false));
        Ok(())
    }
}

/// A PHY that records its operations; calibrating holds its reset, as
/// the QMP PHY does.
struct RecordingPhy(FwNode);

impl PhyOps for RecordingPhy {
    fn init(&self) -> Result {
        log(Event::Phy("init".into()));
        Ok(())
    }
    fn exit(&self) -> Result {
        log(Event::Phy("exit".into()));
        Ok(())
    }
    fn power_on(&self) -> Result {
        log(Event::Phy("on".into()));
        Ok(())
    }
    fn power_off(&self) -> Result {
        log(Event::Phy("off".into()));
        Ok(())
    }
    fn set_mode(&self, mode: PhyMode, submode: u32) -> Result {
        log(Event::Phy(alloc::format!("mode {mode:?} {submode}")));
        Ok(())
    }
    fn calibrate(&self) -> Result {
        let reset = ResetControl::of_get(&self.0, Some(c"ufsphy"))?;
        reset.assert()?;
        log(Event::PhyInReset(phy_in_reset()));
        reset.deassert()?;
        log(Event::PhyInReset(phy_in_reset()));
        log(Event::Phy("calibrate".into()));
        Ok(())
    }
}

/// The clock controller, the host (a reset controller for its PHY) and
/// the PHY.
fn tree() -> (FwNode, FwNode, FwNode) {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("gcc-qcom-test");
    tree.cells("#reset-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("ufshc-qcom-test");
    tree.cells("#reset-cells", &[1]);
    tree.cells("resets", &[1, 0x77]);
    tree.strings("reset-names", &["rst"]);
    tree.cells("phys", &[3]);
    tree.strings("phy-names", &["ufsphy"]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("phy-qcom-test");
    tree.cells("resets", &[2, 0]);
    tree.strings("reset-names", &["ufsphy"]);
    tree.cells("#phy-cells", &[0]);
    tree.cells("phandle", &[3]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let child = |name: &core::ffi::CStr| (*root.get_child_by_name(name).unwrap()).clone();
    (
        child(c"gcc-qcom-test"),
        child(c"ufshc-qcom-test"),
        child(c"phy-qcom-test"),
    )
}

static QCOM_HOST: SpinLock<Option<kernel::scsi::Host>> = SpinLock::new(None);

/// A glue that drives the simulated controller with the Qualcomm variant,
/// as `ufs_qcom`'s probe does with the device tree's resources: the
/// unipro clock at 37.5 MHz, the reference clock at 19.2 MHz.
struct QcomGlue;

struct QcomData {
    hba: Arc<Hba>,
}

kernel::pci_device_table!(
    QCOM_TABLE,
    <QcomGlue as pci::Driver>::IdInfo,
    [(DeviceId::from_id(Vendor::REDHAT, QCOM_DEVICE_ID as u32), ())]
);

impl pci::Driver for QcomGlue {
    type IdInfo = ();
    type Data<'bound> = QcomData;
    const ID_TABLE: pci::IdTable<()> = &QCOM_TABLE;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<QcomData, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            pdev.enable_device_mem()?;
            pdev.set_master();
            let bar = Arc::new(
                pdev.iomap_region_sized::<0x100>(0, c"ufs-qcom")?
                    .into_devres()?,
            );
            let regs: Arc<dyn Regs> = Arc::new(TestRegs(bar));
            let (_, host, phy_node) = NODES.lock().clone().unwrap();
            reset::add_controller(&host, Arc::new(PhyReset(regs.clone())), 1);
            let core_reset = ResetControl::of_get(&host, Some(c"rst"))?;
            let generic_phy = Phy::of_get(&host, c"ufsphy")?;
            let variant = UfsQcomHost::new(
                "ufs-qcom".into(),
                Some(core_reset),
                generic_phy,
                None,
                Vec::new(),
                37_500_000,
            );
            let hba = Hba::new(pdev.as_ref(), "ufs-qcom".into(), regs, Arc::new(variant))?;
            hba.set_polled();
            // The phone's reference clock, the crystal's 19.2 MHz.
            hba.set_dev_ref_clk_hz(19_200_000);
            hba.init()?;
            *QCOM_HOST.lock() = Some(hba.add_scsi_host()?);
            let _ = phy_node;
            Ok(QcomData { hba })
        })
    }

    fn unbind(_dev: &pci::Device<Core<'_>>, this: core::pin::Pin<&QcomData>) {
        drop(QCOM_HOST.lock().take());
        this.hba.exit();
        // The PHY's reset held the registers mapped, as the driver's
        // `ResetProvider` would.
        if let Some((_, host, _)) = NODES.lock().clone() {
            reset::del_controller(&host);
        }
    }
}

static QCOM_GLUE: pci::Adapter<QcomGlue> = pci::Adapter::new("ufs-qcom-test");

fn qcom_controller(version: u32) -> Arc<Controller> {
    let controller = add_function(QCOM_FUNCTION, QCOM_DEVICE_ID, 0x40, false);
    super::set_reg(&controller.region, REG_UFS_HW_VERSION, version);
    *REGION.lock() = Some(controller.region.clone());
    controller
}

#[test]
fn the_qualcomm_variant_powers_the_phy_up_and_stays_read_only() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let nodes = tree();
    let (gcc, host, phy_node) = nodes.clone();
    *NODES.lock() = Some(nodes);
    reset::add_controller(&gcc, Arc::new(Gcc), 0x100);
    kernel::phy::add_provider(
        &phy_node,
        Phy::new(Arc::new(RecordingPhy(phy_node.clone()))),
    );
    LOG.lock().clear();

    // Version 3.1.0: SDM845's.
    let controller = qcom_controller(0x3001_0000);
    let bus: &'static pci::Bus = Box::leak(Box::new(pci::Bus::new()));
    bus.register(&QCOM_GLUE);
    bus.populate();
    assert!(
        bus.devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some("ufs-qcom-test"))
    );

    // The PHY is powered at init, then the host is reset, and the PHY
    // initialised for HS rate B gear 2, powered, and calibrated in reset.
    let phy = |name: &str| Event::Phy(name.into());
    assert_eq!(
        *LOG.lock(),
        [
            phy("on"),
            Event::CoreReset(true),
            Event::CoreReset(false),
            phy("off"),
            phy("init"),
            phy("mode UfsHsB 2"),
            phy("on"),
            Event::PhyInReset(true),
            Event::PhyInReset(false),
            phy("calibrate"),
        ]
    );
    let cfg1 = reg(&controller.region, REG_UFS_CFG1);
    assert_eq!(
        cfg1 & (QUNIPRO_SEL | UFS_PHY_SOFT_RESET),
        QUNIPRO_SEL,
        "UniPro selected, the PHY out of reset"
    );

    // UIC: the PHY's transmitter checked for HIBERN8 after the enable;
    // before link startup, the unipro clock's 38 cycles per microsecond
    // and line control off on the one connected lane.
    let uic = controller.uic.lock().clone();
    let at = |command: (u32, u32, u32)| {
        uic.iter()
            .position(|seen| *seen == command)
            .unwrap_or_else(|| panic!("{command:x?} not in {uic:x?}"))
    };
    let hibern8 = at((UIC_CMD_DME_GET, uic_arg_mib_sel(MPHY_TX_FSM_STATE, 0), 0));
    let clk_ctrl = at((UIC_CMD_DME_SET, uic_arg_mib(DME_VS_CORE_CLK_CTRL), 38));
    let lcc = at((UIC_CMD_DME_SET, uic_arg_mib_sel(TX_LCC_ENABLE, 0), 0));
    let startup = at((UIC_CMD_DME_LINK_STARTUP, 0, 0));
    assert!(
        hibern8 < clk_ctrl && clk_ctrl < lcc && lcc < startup,
        "{uic:x?}"
    );
    // Before link startup, nothing but the host's own attributes was
    // set.
    assert!(
        uic[..startup]
            .iter()
            .filter(|(command, ..)| *command == UIC_CMD_DME_SET)
            .all(|(_, attr, _)| *attr == uic_arg_mib(DME_VS_CORE_CLK_CTRL)
                || *attr == uic_arg_mib_sel(TX_LCC_ENABLE, 0)),
        "{uic:x?}"
    );

    // Then high speed: bRefClkFreq read and found right (19.2 MHz), the
    // Samsung device's longer HS-G1 sync, no de-emphasis on the one
    // lane, the device's reference clock on, and the change, to the
    // gear the simulated link offers (1, below the host's 3).
    let seen = controller.seen.lock().clone();
    assert!(seen.contains(&(UPIU_TRANSACTION_QUERY_REQ, UPIU_QUERY_OPCODE_READ_ATTR)));
    let order = [
        startup,
        at((
            UIC_CMD_DME_PEER_SET,
            uic_arg_mib(PA_TX_HSG1_SYNC_LENGTH),
            PA_TX_HSG1_SYNC_LENGTH_VAL,
        )),
        at((UIC_CMD_DME_SET, uic_arg_mib_sel(TX_HS_EQUALIZER, 0), 0)),
        at((UIC_CMD_DME_SET, uic_arg_mib(PA_TXGEAR), 1)),
        at((
            UIC_CMD_DME_SET,
            uic_arg_mib(PA_PWRMODE),
            FAST_MODE << 4 | FAST_MODE,
        )),
    ];
    assert!(order.is_sorted(), "{order:?} in {uic:x?}");
    assert_ne!(reg(&controller.region, REG_UFS_CFG1) & DEV_REF_CLK_EN, 0);

    // The disk reads, and refuses to write.
    let entry = genhd::disks()
        .into_iter()
        .filter(|entry| entry.parent.is_none())
        .find(|entry| Disk::new(entry.device.clone()).read(0, 1).unwrap()[0] == 0x40)
        .expect("the disk is listed");
    let disk = Disk::new(entry.device.clone());
    assert!(disk.read_only());
    assert_eq!(disk.read(2, 1).unwrap(), vec![0x42; BLOCK_SIZE]);
    assert_eq!(
        disk.write(2, vec![0; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );

    // Unbinding stops the controller and lets the PHY go.
    LOG.lock().clear();
    bus.unregister("ufs-qcom-test");
    assert!(genhd::find(&entry.name).is_none());
    assert_eq!(*LOG.lock(), [phy("off"), phy("exit")]);
    // The disk held its controller's registers mapped.
    drop((disk, entry));

    // A device that expects another reference clock: its bRefClkFreq
    // would have to be written, which Kestrel does not do. The device is
    // reset, the link brought up again and left in PWM; the disk reads.
    let pwr_mode_changes = |controller: &Controller| {
        controller
            .uic
            .lock()
            .iter()
            .filter(|seen| seen.0 == UIC_CMD_DME_SET && seen.1 == uic_arg_mib(PA_PWRMODE))
            .count()
    };
    let link_startups = |controller: &Controller| {
        controller
            .uic
            .lock()
            .iter()
            .filter(|seen| seen.0 == UIC_CMD_DME_LINK_STARTUP)
            .count()
    };
    let reads_again = || {
        let entry = genhd::disks()
            .into_iter()
            .filter(|entry| entry.parent.is_none())
            .find(|entry| Disk::new(entry.device.clone()).read(0, 1).unwrap()[0] == 0x40)
            .expect("the disk is listed");
        let disk = Disk::new(entry.device.clone());
        assert_eq!(disk.read(3, 1).unwrap(), vec![0x43; BLOCK_SIZE]);
    };
    controller.uic.lock().clear();
    controller.ref_clk_freq.store(1, Ordering::Relaxed);
    bus.register(&QCOM_GLUE);
    bus.populate();
    assert_eq!(pwr_mode_changes(&controller), 0);
    assert_eq!(link_startups(&controller), 2, "brought up again");
    reads_again();
    bus.unregister("ufs-qcom-test");

    // A change that fails: brought up again, in PWM.
    controller.uic.lock().clear();
    controller.ref_clk_freq.store(0, Ordering::Relaxed);
    controller.fail_pwr_mode.store(true, Ordering::Relaxed);
    bus.register(&QCOM_GLUE);
    bus.populate();
    assert_eq!(pwr_mode_changes(&controller), 1);
    assert_eq!(link_startups(&controller), 2, "brought up again");
    reads_again();
    bus.unregister("ufs-qcom-test");
    controller.fail_pwr_mode.store(false, Ordering::Relaxed);

    // A controller of another version is refused before anything is
    // powered.
    LOG.lock().clear();
    super::set_reg(&controller.region, REG_UFS_HW_VERSION, 0x4000_0000);
    bus.register(&QCOM_GLUE);
    bus.populate();
    assert!(
        !bus.devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some("ufs-qcom-test"))
    );
    let log = LOG.lock().clone();
    assert!(log.is_empty(), "{log:?}");
    bus.unregister("ufs-qcom-test");
    kernel::phy::del_provider(&phy_node);
    reset::del_controller(&gcc);
    reset::del_controller(&host);
}
