// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the GENI wrapper and its serial engine helpers against a
//! simulated QUP.

use std::boxed::Box;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use kernel::device::Core;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;

use crate::qcom_geni_se::*;
use crate::testing::qup::{self, FakeQup, SE_RATES};

/// The fake QUP is global: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// What the protocol driver saw while probing, checked by the test.
static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn seen(line: String) {
    SEEN.lock().unwrap().push(line);
}

/// A protocol driver of the kind `i2c-qcom-geni` is, using the helpers as
/// it would.
struct Proto;

kernel::of_device_table!(
    PROTO_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,geni-proto"), ())]
);

impl platform::Driver for Proto {
    type IdInfo = ();
    type Data<'bound> = GeniSe;
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&PROTO_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<GeniSe, Error> + 'bound {
        let se = GeniSe::new(pdev)?;
        seen(format!("before: {:?}", se.readl(GENI_FW_REVISION_RO).err()));
        se.resources_on()?;
        seen(format!("proto: {}", se.read_proto()?));
        seen(format!("version: {:#x}", se.get_qup_hw_version()?));
        seen(format!(
            "fifo: {} {} {}",
            se.get_tx_fifo_depth()?,
            se.get_tx_fifo_width()?,
            se.get_rx_fifo_depth()?
        ));
        se.init(15, 14)?;
        se.select_mode(XferMode::Dma)?;
        seen(format!(
            "dma mode: {}",
            se.readl(SE_GENI_DMA_MODE_EN)? & GENI_DMA_MODE_EN
        ));
        seen(format!("gpi: {:?}", se.select_mode(XferMode::GpiDma).err()));
        // The simulated wrapper has no `iommus`: no DMA.
        seen(format!(
            "dma: {} {:?}",
            se.dma_available(),
            se.tx_dma_prep(&[1]).err()
        ));
        se.select_mode(XferMode::Fifo)?;
        seen(format!(
            "fifo mode: {}",
            se.readl(SE_GENI_DMA_MODE_EN)? & GENI_DMA_MODE_EN
        ));
        se.config_packing(8, 4, true, true, true)?;
        seen(format!("table: {:?}", se.clk_tbl_get()));
        seen(format!("match: {:?}", se.clk_freq_match(19_200_000, true)));
        let (_, rate) = se.clk_freq_match(3_500_000, false)?;
        se.set_rate(rate)?;
        se.setup_m_cmd(2, 0x1234)?;
        // Off again: access is refused, and on hardware would have hung.
        se.resources_off();
        seen(format!("after: {:?}", se.readl(SE_GENI_M_CMD0).err()));
        se.resources_on()?;
        Ok(se)
    }
}

static PROTO: Adapter<Proto> = Adapter::new("geni-proto");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    qup::tree(|tree| qup::engine_node(tree, "test,geni-proto", |_| {}))
}

fn reg(qup: &FakeQup, offset: usize) -> u32 {
    qup.engine.get(offset, 4) as u32
}

#[test]
fn engines_are_set_up_and_never_touched_unclocked() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    SEEN.lock().unwrap().clear();
    let qup = qup::fake_qup(GENI_SE_I2C, None);

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&PROTO);
    bus.populate(tree());
    crate::qcom_geni_se::THIS_MODULE.init_on(bus);
    let devices = bus.devices();
    let bound = |name: &str| {
        devices
            .iter()
            .find(|(dev, _, _)| dev.to_str() == Ok(name))
            .and_then(|(_, _, driver)| *driver)
    };
    assert_eq!(bound("ac0000.geniqup"), Some("geni_se_qup"));
    assert_eq!(bound("a80000.geni-proto"), Some("geni-proto"));

    let fifo_mode =
        M_CMD_DONE_EN | M_TX_FIFO_WATERMARK_EN | M_RX_FIFO_WATERMARK_EN | M_RX_FIFO_LAST_EN;
    let table: Vec<u64> = SE_RATES.to_vec();
    assert_eq!(
        *SEEN.lock().unwrap(),
        [
            "before: Some(EIO)".to_string(),
            format!("proto: {GENI_SE_I2C}"),
            format!("version: {:#x}", qup::HW_VERSION),
            "fifo: 16 32 16".to_string(),
            "dma mode: 1".to_string(),
            "gpi: Some(EOPNOTSUPP)".to_string(),
            "dma: false Some(EINVAL)".to_string(),
            "fifo mode: 0".to_string(),
            format!("table: {table:?}"),
            "match: Ok((2, 19200000))".to_string(),
            "after: Some(EIO)".to_string(),
        ]
    );
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
    assert!(qup.clocks_on());
    // 3.5 MHz: 80 MHz divided by 23 comes closest from below.
    assert_eq!(qup.se_rate(), 80_000_000);

    // geni_se_init and the FIFO mode.
    assert_eq!(reg(&qup, SE_GENI_RX_WATERMARK_REG), 15);
    assert_eq!(reg(&qup, SE_GENI_RX_RFR_WATERMARK_REG), 14);
    assert_eq!(reg(&qup, SE_GENI_CGC_CTRL), 0x7f);
    assert_eq!(reg(&qup, GENI_OUTPUT_CTRL), 0x7f);
    assert_eq!(reg(&qup, GENI_FORCE_DEFAULT_REG), FORCE_DEFAULT);
    assert_eq!(reg(&qup, SE_GENI_DMA_MODE_EN), 0);
    assert_eq!(reg(&qup, SE_IRQ_EN), 0xffff_ffff);
    assert_eq!(
        reg(&qup, SE_GENI_M_IRQ_EN),
        M_COMMON_GENI_M_IRQ_EN | fifo_mode
    );
    assert_eq!(reg(&qup, SE_GENI_S_IRQ_EN), S_COMMON_GENI_S_IRQ_EN);
    let (cfg0, cfg1) = packing_cfg(8, 4, true).unwrap();
    assert_eq!(reg(&qup, SE_GENI_TX_PACKING_CFG0), cfg0);
    assert_eq!(reg(&qup, SE_GENI_RX_PACKING_CFG1), cfg1);
    assert_eq!(reg(&qup, SE_GENI_BYTE_GRAN), 0);
    assert_eq!(reg(&qup, SE_GENI_M_CMD0), (2 << M_OPCODE_SHFT) | 0x1234);

    // Unbinding the wrapper takes its engines with it, and their clocks
    // go off.
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert!(!qup.any_clock_on());
    assert!(
        !bus.devices()
            .iter()
            .any(|(dev, _, _)| dev.to_str() == Ok("a80000.geni-proto"))
    );
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
}

#[test]
fn an_engine_without_its_wrapper_is_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    SEEN.lock().unwrap().clear();
    let qup = qup::fake_qup(GENI_SE_UART, None);
    // The wrapper's driver is not loaded: the engine finds nothing shared.
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&PROTO);
    bus.populate(qup::tree(|tree| {
        tree.begin("engine@a80000");
        tree.strings("compatible", &["test,geni-proto"]);
        tree.cells("reg", &[qup::ENGINE, 0x4000]);
        tree.end();
    }));
    assert!(SEEN.lock().unwrap().is_empty());
    assert!(!qup.any_clock_on());
}

/// One packing vector as Linux's comment in `geni-se.c` writes it: the
/// start bit, the direction (1: MSB first), the length less one, and
/// whether it is the last.
fn vector(start: u32, msb: bool, len: u32, stop: bool) -> u32 {
    start << 5 | u32::from(msb) << 4 | len << 1 | u32::from(stop)
}

fn cfg(vectors: [u32; 4]) -> (u32, u32) {
    (vectors[0] | vectors[1] << 10, vectors[2] | vectors[3] << 10)
}

#[test]
fn packing_follows_linuxs_examples() {
    // Example 1: 7-bit words, four to an entry, MSB first.
    assert_eq!(
        packing_cfg(7, 4, true),
        Some(cfg([
            vector(6, true, 6, false),
            vector(14, true, 6, false),
            vector(22, true, 6, false),
            vector(30, true, 6, true),
        ]))
    );
    // Example 2: 15-bit words, two to an entry, LSB first.
    assert_eq!(
        packing_cfg(15, 2, false),
        Some(cfg([
            vector(0, false, 7, false),
            vector(8, false, 6, false),
            vector(16, false, 7, false),
            vector(24, false, 6, true),
        ]))
    );
    // Example 3: 23-bit words, one to an entry, MSB first.
    assert_eq!(
        packing_cfg(23, 1, true),
        Some(cfg([
            vector(22, true, 7, false),
            vector(14, true, 7, false),
            vector(6, true, 6, true),
            0,
        ]))
    );
    // More than four vectors, or no bits, change nothing.
    assert_eq!(packing_cfg(8, 5, true), None);
    assert_eq!(packing_cfg(0, 4, true), None);
    assert_eq!(packing_cfg(u32::MAX, 4, true), None);
}

#[test]
fn clock_levels_match_as_linuxs_do() {
    // 115200 baud with 16 samples a bit: 7.3728 MHz divided by 4.
    assert_eq!(
        clk_freq_match(&SE_RATES, 1_843_200, true),
        Ok((0, 7_372_800))
    );
    assert_eq!(
        clk_freq_match(&SE_RATES, 19_200_000, true),
        Ok((2, 19_200_000))
    );
    // No level divides down to 3.5 MHz: the closest below, or ENOKEY.
    assert_eq!(
        clk_freq_match(&SE_RATES, 3_500_000, false),
        Ok((7, 80_000_000))
    );
    assert_eq!(clk_freq_match(&SE_RATES, 3_500_000, true), Err(ENOKEY));
    // Above every level: the highest, undivided.
    assert_eq!(
        clk_freq_match(&SE_RATES, 200_000_000, false),
        Ok((9, 100_000_000))
    );
    assert_eq!(clk_freq_match(&[], 1, false), Err(EINVAL));
    assert_eq!(clk_freq_match(&SE_RATES, 0, false), Err(EINVAL));
}

/// A protocol driver that moves data with the engine's DMA.
struct DmaProto;

kernel::of_device_table!(
    DMA_PROTO_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,geni-dma"), ())]
);

impl platform::Driver for DmaProto {
    type IdInfo = ();
    type Data<'bound> = GeniSe;
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&DMA_PROTO_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<GeniSe, Error> + 'bound {
        let se = GeniSe::new(pdev)?;
        se.resources_on()?;
        se.init(15, 14)?;
        se.select_mode(XferMode::Dma)?;
        seen(format!("dma: {}", se.dma_available()));
        let tx = se.tx_dma_prep(b"hello")?;
        let iova =
            u64::from(se.readl(SE_DMA_TX_PTR_L)?) | u64::from(se.readl(SE_DMA_TX_PTR_H)?) << 32;
        seen(format!(
            "tx: {} {} {} {:?}",
            iova == tx.iova(),
            se.readl(SE_DMA_TX_LEN)?,
            se.readl(SE_DMA_TX_ATTR)?,
            kernel::dma::fake::device_read(tx.iova(), 5)
        ));
        let rx = se.rx_dma_prep(4)?;
        let iova =
            u64::from(se.readl(SE_DMA_RX_PTR_L)?) | u64::from(se.readl(SE_DMA_RX_PTR_H)?) << 32;
        // The engine receives three bytes.
        assert!(kernel::dma::fake::device_write(rx.iova(), &[7, 8, 9]));
        let mut out = [0u8; 4];
        rx.copy_to(&mut out)?;
        seen(format!(
            "rx: {} {} {:?}",
            iova == rx.iova(),
            se.readl(SE_DMA_RX_LEN)?,
            out
        ));
        let gone = tx.iova();
        se.tx_dma_unprep(tx);
        se.rx_dma_unprep(rx);
        seen(format!(
            "after: {:?}",
            kernel::dma::fake::device_read(gone, 1)
        ));
        Ok(se)
    }
}

static DMA_PROTO: Adapter<DmaProto> = Adapter::new("geni-dma");

#[test]
fn engines_behind_an_iommu_do_dma_through_the_wrapper() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    SEEN.lock().unwrap().clear();
    let qup = qup::fake_qup(GENI_SE_I2C, None);
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&DMA_PROTO);
    bus.populate(qup::tree_with_dma(|tree| {
        qup::engine_node(tree, "test,geni-dma", |_| {})
    }));
    crate::qcom_geni_se::THIS_MODULE.init_on(bus);
    assert!(
        bus.devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some("geni-dma")),
        "the driver bound"
    );
    assert_eq!(
        *SEEN.lock().unwrap(),
        [
            "dma: true".to_string(),
            "tx: true 5 1 Some([104, 101, 108, 108, 111])".to_string(),
            "rx: true 4 [7, 8, 9, 0]".to_string(),
            "after: None".to_string(),
        ]
    );
    assert_eq!(reg(&qup, SE_GENI_DMA_MODE_EN) & GENI_DMA_MODE_EN, 1);
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
    // The clocks are shared with the other tests: leave them off.
    assert!(bus.unbind(c"a80000.geni-dma"));
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert!(!qup.any_clock_on());
}

/// What [`OppProto`] saw: whether the engine had an OPP table, and the
/// rail's level after each step.
static RAIL_SEEN: Mutex<Vec<(&'static str, u32)>> = Mutex::new(Vec::new());

/// A rail that records the performance state it runs at, as RPMh's CX.
#[derive(Default)]
struct Rail(core::sync::atomic::AtomicU32);

impl kernel::pm_domain::PowerDomainOps for Rail {
    fn set_performance_state(&self, state: u32) -> Result {
        self.0.store(state, Ordering::Release);
        Ok(())
    }
}

static RAIL: Mutex<Option<Arc<Rail>>> = Mutex::new(None);

fn rail_level() -> u32 {
    RAIL.lock()
        .unwrap()
        .as_ref()
        .map_or(0, |rail| rail.0.load(Ordering::Acquire))
}

/// A protocol driver that sets the engine's rate as `qcom_geni_serial`
/// does.
struct OppProto;

kernel::of_device_table!(
    OPP_PROTO_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,geni-opp"), ())]
);

impl platform::Driver for OppProto {
    type IdInfo = ();
    type Data<'bound> = GeniSe;
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&OPP_PROTO_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<GeniSe, Error> + 'bound {
        let se = GeniSe::new(pdev)?;
        let mut seen = RAIL_SEEN.lock().unwrap();
        seen.push(("has_opp", u32::from(se.has_opp())));
        se.resources_on()?;
        // A UART at 115200 baud: 7.3728 MHz, under the 50 MHz OPP.
        se.set_rate(SE_RATES[0])?;
        seen.push(("uart", rail_level()));
        se.set_rate(80_000_000)?;
        seen.push(("80 MHz", rail_level()));
        se.resources_off();
        seen.push(("off", rail_level()));
        se.resources_on()?;
        se.set_rate(SE_RATES[2])?;
        seen.push(("on again", rail_level()));
        Ok(se)
    }
}

static OPP_PROTO: Adapter<OppProto> = Adapter::new("geni-opp");

/// SDM845's QUP OPP table, and the CX rail's levels it requires. The
/// test puts them, and the rail, inside the engine's node: references
/// reach them wherever they are.
fn opp_tree() -> kestrel_core::fdt::Fdt<'static> {
    const RAIL_PHANDLE: u32 = 0x40;
    const TABLE: u32 = 0x41;
    // RPMH_REGULATOR_LEVEL_MIN_SVS, LOW_SVS, SVS and NOM.
    const LEVELS: [(u32, u32); 4] = [(0x42, 48), (0x43, 64), (0x44, 128), (0x45, 256)];
    qup::tree(|tree| {
        qup::engine_node(tree, "test,geni-opp", |tree| {
            tree.cells("power-domains", &[RAIL_PHANDLE]);
            tree.cells("operating-points-v2", &[TABLE]);
            tree.begin("rail");
            tree.cells("#power-domain-cells", &[0]);
            tree.cells("phandle", &[RAIL_PHANDLE]);
            tree.begin("opp-table");
            tree.strings("compatible", &["operating-points-v2"]);
            for (phandle, level) in LEVELS {
                tree.begin(&format!("opp{level}"));
                tree.cells("opp-level", &[level]);
                tree.cells("phandle", &[phandle]);
                tree.end();
            }
            tree.end();
            tree.end();
            tree.begin("opp-table-qup");
            tree.strings("compatible", &["operating-points-v2"]);
            tree.cells("phandle", &[TABLE]);
            for (mhz, (phandle, _)) in [50u64, 75, 100, 128].into_iter().zip(LEVELS) {
                let hz = mhz * 1_000_000;
                tree.begin(&format!("opp-{hz}"));
                tree.cells("opp-hz", &[(hz >> 32) as u32, hz as u32]);
                tree.cells("required-opps", &[phandle]);
                tree.end();
            }
            tree.end();
        })
    })
}

#[test]
fn an_engines_rate_votes_for_the_rail_level_its_opp_needs() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    RAIL_SEEN.lock().unwrap().clear();
    let qup = qup::fake_qup(GENI_SE_UART, None);
    let tree = opp_tree();
    let rail_node = kernel::device::property::FwNode::root(tree)
        .and_then(|root| root.get_child_by_name(c"geniqup@ac0000"))
        .and_then(|wrapper| wrapper.get_child_by_name(c"geni-opp@a80000"))
        .and_then(|engine| engine.get_child_by_name(c"rail"))
        .expect("the rail's node");
    let rail = Arc::new(Rail::default());
    *RAIL.lock().unwrap() = Some(rail.clone());
    let domain = kernel::pm_domain::GenericPmDomain::new("cx", rail, false).unwrap();
    kernel::pm_domain::add_provider_simple(&rail_node, domain);

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&OPP_PROTO);
    bus.populate(tree);
    crate::qcom_geni_se::THIS_MODULE.init_on(bus);
    assert_eq!(
        *RAIL_SEEN.lock().unwrap(),
        [
            ("has_opp", 1),
            ("uart", 48),
            ("80 MHz", 128),
            ("off", 0),
            ("on again", 48)
        ]
    );
    assert_eq!(
        qup.se_rate(),
        SE_RATES[2],
        "the clock runs at the rate asked for"
    );

    // Unbound, the engine's vote goes.
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert_eq!(rail_level(), 0);
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
}
