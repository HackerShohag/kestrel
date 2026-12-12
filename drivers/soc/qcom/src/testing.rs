// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Help for host tests of RPMh and its clients: a simulated RSC, a
//! command DB image, and the RSC's device tree node.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kernel::io::fake;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;

/// Where the simulated RSC's DRV 2 registers are.
pub const DRV2: u32 = 0x179e_0000;
const TCS_BASE: usize = 0xd00;
const TCS_STRIDE: usize = 672;
const CMD_STRIDE: usize = 20;
/// The phandle of the GIC in [`rsc_tree`]'s tree.
pub const GIC_PHANDLE: u32 = 1;

/// What the simulated RPMh received: (TCS, address, data) per command.
static SENT: SpinLock<Vec<(usize, u32, u32)>> = kernel::sync::SpinLock::__new(Vec::new());

/// The commands the simulated RPMh received so far.
pub fn sent() -> Vec<(usize, u32, u32)> {
    SENT.lock().clone()
}

/// What a read of an address gets, where it is not 0x1234.
static READS: SpinLock<Vec<(u32, u32)>> = kernel::sync::SpinLock::__new(Vec::new());

/// Make a read of `addr` get `data`, as if the boot loader had voted it.
pub fn set_read(addr: u32, data: u32) {
    let mut reads = READS.lock();
    reads.retain(|&(at, _)| at != addr);
    reads.push((addr, data));
}

fn read_value(addr: u32) -> u32 {
    READS
        .lock()
        .iter()
        .find(|&&(at, _)| at == addr)
        .map_or(0x1234, |&(_, data)| data)
}

/// A simulated RSC version 2.7, at [`DRV2`]: its active TCSes complete as
/// soon as they are triggered (the commands are recorded, the TCS's
/// status bit is set and its interrupt, SPI 5, raised), and a read gets
/// 0x1234 or what [`set_read`] gave for its address.
pub fn fake_rsc() -> Arc<fake::Region> {
    let region = fake::add(DRV2 as usize, 0x10000);
    region.set(0, 4, 0x0002_0700);
    // Eight TCSes for DRV 2, sixteen commands each.
    region.set(0x0c, 4, (8 << 12) | (16 << 27));
    region.set_model(Box::new(|region, offset, _, write| {
        let tcs_reg = offset.checked_sub(TCS_BASE)?;
        match (tcs_reg, write) {
            // IRQ_CLEAR: drop the status bits written.
            (0x08, Some(value)) => {
                region.set(TCS_BASE + 4, 4, region.get(TCS_BASE + 4, 4) & !value);
                Some(0)
            }
            (reg, Some(value)) if reg % TCS_STRIDE == 0x14 => {
                region.set(offset, 4, value);
                let tcs = reg / TCS_STRIDE;
                if value & (1 << 24) != 0 {
                    let tcs_regs = TCS_BASE + tcs * TCS_STRIDE;
                    let enabled = region.get(tcs_regs + 0x1c, 4);
                    let mut response = 0x1234;
                    for cmd in (0..16).filter(|cmd| enabled & (1 << cmd) != 0) {
                        let addr = region.get(tcs_regs + 0x34 + cmd * CMD_STRIDE, 4) as u32;
                        let data = region.get(tcs_regs + 0x38 + cmd * CMD_STRIDE, 4) as u32;
                        SENT.lock().push((tcs, addr, data));
                        response = read_value(addr);
                    }
                    region.set(tcs_regs + 0x40, 4, u64::from(response));
                    region.set(TCS_BASE + 4, 4, region.get(TCS_BASE + 4, 4) | 1 << tcs);
                    kernel::irq::fake::raise(5 + 32);
                }
                Some(0)
            }
            _ => None,
        }
    }));
    region
}

/// A command DB image with `entries` (id, address, aux data), each its
/// own slave type of its address's.
pub fn cmd_db_image(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    const HEADER_OFFSET: usize = 8;
    const RSC_HDR_SIZE: usize = 16;
    const DATA_OFFSET: usize = HEADER_OFFSET + 8 * RSC_HDR_SIZE + 8;
    const ENTRY: usize = 24;
    let mut db = vec![0u8; DATA_OFFSET + 0x1000];
    db[4..8].copy_from_slice(&[0xdb, 0x30, 0x03, 0x0c]);
    // One slave holding every entry, then the aux data after the entries.
    let rsc = HEADER_OFFSET;
    let data_offset = entries.len() * ENTRY;
    db[rsc..rsc + 2].copy_from_slice(&3u16.to_le_bytes());
    db[rsc + 4..rsc + 6].copy_from_slice(&(data_offset as u16).to_le_bytes());
    db[rsc + 6..rsc + 8].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut aux_at = 0;
    for (i, (id, addr, aux)) in entries.iter().enumerate() {
        let at = DATA_OFFSET + i * ENTRY;
        db[at..at + id.len()].copy_from_slice(id.as_bytes());
        db[at + 16..at + 20].copy_from_slice(&addr.to_le_bytes());
        db[at + 20..at + 22].copy_from_slice(&(aux.len() as u16).to_le_bytes());
        db[at + 22..at + 24].copy_from_slice(&(aux_at as u16).to_le_bytes());
        let data = DATA_OFFSET + data_offset + aux_at;
        db[data..data + aux.len()].copy_from_slice(aux);
        aux_at += aux.len();
    }
    db
}

/// A tree with a GIC and the SDM845's apps RSC at its address, whose
/// children `children` adds.
pub fn rsc_tree(children: impl FnOnce(&mut FdtBuilder)) -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[GIC_PHANDLE]);
    tree.end();
    tree.begin("xo-board");
    tree.strings("compatible", &["fixed-clock"]);
    tree.cells("clock-frequency", &[38_400_000]);
    tree.cells("#clock-cells", &[0]);
    tree.strings("clock-output-names", &["xo_board"]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("rsc@179c0000");
    tree.strings(
        "compatible",
        &["qcom,sdm845-rpmh-apps-rsc", "qcom,rpmh-rsc"],
    );
    tree.strings("label", &["apps_rsc"]);
    tree.cells(
        "reg",
        &[0x179c_0000, 0x10000, 0x179d_0000, 0x10000, DRV2, 0x10000],
    );
    tree.strings("reg-names", &["drv-0", "drv-1", "drv-2"]);
    tree.cells("interrupt-parent", &[GIC_PHANDLE]);
    tree.cells("interrupts", &[0, 3, 4, 0, 4, 4, 0, 5, 4]);
    tree.cells("qcom,tcs-offset", &[0xd00]);
    tree.cells("qcom,drv-id", &[2]);
    tree.cells("qcom,tcs-config", &[2, 2, 0, 3, 1, 3, 3, 1]);
    children(&mut tree);
    tree.end();
    tree.end();
    tree.finish()
}

/// A simulated QUP wrapper: its clocks, its registers and one serial
/// engine's, for host tests of the GENI drivers. Its tests must run one
/// at a time: the clocks and the register ranges are global.
pub mod qup {
    use alloc::boxed::Box;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    use kernel::clk::provider::{self, ClkInitData, ClkOps, OneCell, RateRequest};
    use kernel::device::property::FwNode;
    use kernel::io::fake;
    use kernel::prelude::*;
    use kernel::str::CString;
    use kernel::sync::SpinLock;
    use kernel::testing::FdtBuilder;

    use crate::qcom_geni_se::{GENI_FW_REVISION_RO, SE_HW_PARAM_0, SE_HW_PARAM_1};

    /// The GIC's phandle.
    pub const GIC_PHANDLE: u32 = 1;
    /// The simulated clock controller's phandle; its clocks 0 and 1 are
    /// the wrapper's AHB clocks and clock 2 is the engine's.
    pub const GCC_PHANDLE: u32 = 2;
    /// The phandle of the IOMMU the DMA tree's wrapper is behind (no node:
    /// the simulated IOMMU looks at `iommus` alone).
    pub const SMMU_PHANDLE: u32 = 3;
    /// Where the wrapper's registers are, as on SDM845's QUP 1.
    pub const WRAPPER: u32 = 0x00ac_0000;
    /// Where the engine's registers are, as SDM845's QUP 1 SE 0.
    pub const ENGINE: u32 = 0x00a8_0000;
    /// The engine's interrupt: SPI 353, interrupt 385 of the GIC's.
    pub const ENGINE_SPI: u32 = 353;
    /// The QUP's hardware version: 1.2.0, SDM845's.
    pub const HW_VERSION: u32 = 0x1002_0000;
    /// The engine's FIFOs: 16 words deep, 32 bits wide.
    pub const FIFO_DEPTH: u32 = 16;
    /// The rates the engine's clock runs at, as SDM845's QUP RCGs' DFS
    /// levels.
    pub const SE_RATES: [u64; 10] = [
        7_372_800,
        14_745_600,
        19_200_000,
        29_491_200,
        32_000_000,
        48_000_000,
        64_000_000,
        80_000_000,
        96_000_000,
        100_000_000,
    ];

    /// A gate that remembers whether it is on.
    struct Gate(AtomicBool);

    impl ClkOps for Gate {
        fn enable(&self) -> Result {
            self.0.store(true, Ordering::Release);
            Ok(())
        }
        fn disable(&self) {
            self.0.store(false, Ordering::Release);
        }
    }

    /// The engine's clock: a gate over a clock that runs at one of
    /// [`SE_RATES`] and rounds up to the next one, or down to the
    /// highest, as Qualcomm's RCGs do.
    struct SeClock {
        on: AtomicBool,
        rate: AtomicU64,
    }

    impl ClkOps for SeClock {
        fn enable(&self) -> Result {
            self.on.store(true, Ordering::Release);
            Ok(())
        }
        fn disable(&self) {
            self.on.store(false, Ordering::Release);
        }
        fn recalc_rate(&self, _parent_rate: u64) -> u64 {
            self.rate.load(Ordering::Acquire)
        }
        fn determine_rate(&self, request: &mut RateRequest, _flags: u32, _current: u64) -> Result {
            request.rate = SE_RATES
                .iter()
                .copied()
                .find(|&rate| rate >= request.rate)
                .unwrap_or(SE_RATES[SE_RATES.len() - 1]);
            Ok(())
        }
        fn set_rate(&self, rate: u64, _parent_rate: u64) -> Result {
            if !SE_RATES.contains(&rate) {
                return Err(EINVAL);
            }
            self.rate.store(rate, Ordering::Release);
            Ok(())
        }
    }

    struct Clocks {
        ahb: [Arc<Gate>; 2],
        se: Arc<SeClock>,
    }

    /// Registered once per test program: clock names are global.
    static CLOCKS: SpinLock<Option<Arc<Clocks>>> = SpinLock::__new(None);

    fn clocks() -> Arc<Clocks> {
        let mut clocks = CLOCKS.lock();
        if let Some(clocks) = clocks.as_ref() {
            return clocks.clone();
        }
        let new = Arc::new(Clocks {
            ahb: [
                Arc::new(Gate(AtomicBool::new(false))),
                Arc::new(Gate(AtomicBool::new(false))),
            ],
            se: Arc::new(SeClock {
                on: AtomicBool::new(false),
                rate: AtomicU64::new(SE_RATES[2]),
            }),
        });
        let node = FwNode::root(tree(|_| {}))
            .and_then(|root| root.get_child_by_name(c"clock-controller"))
            .expect("the clock controller's node");
        let register = |name: &str, ops: Arc<dyn ClkOps>| {
            let init = ClkInitData {
                name: CString::try_from_str(name).unwrap(),
                parents: Vec::new(),
                flags: 0,
            };
            provider::register(Some(&node), init, ops).unwrap()
        };
        let hws = vec![
            Some(register("qup_m_ahb", new.ahb[0].clone())),
            Some(register("qup_s_ahb", new.ahb[1].clone())),
            Some(register("qup_se0", new.se.clone())),
        ];
        provider::add_hw_provider(&node, Arc::new(OneCell(hws)));
        *clocks = Some(new.clone());
        new
    }

    /// The simulated QUP's registers and what happened to them.
    pub struct FakeQup {
        /// The wrapper's registers.
        pub wrapper: Arc<fake::Region>,
        /// The engine's registers.
        pub engine: Arc<fake::Region>,
        /// How many register accesses came while a clock they need was
        /// off: on hardware, each would have hung the SoC.
        pub unclocked: Arc<AtomicU32>,
        clocks: Arc<Clocks>,
    }

    impl FakeQup {
        /// Whether the wrapper's and the engine's clocks are all on.
        pub fn clocks_on(&self) -> bool {
            self.clocks
                .ahb
                .iter()
                .all(|gate| gate.0.load(Ordering::Acquire))
                && self.clocks.se.on.load(Ordering::Acquire)
        }

        /// Whether any of them is on.
        pub fn any_clock_on(&self) -> bool {
            self.clocks
                .ahb
                .iter()
                .any(|gate| gate.0.load(Ordering::Acquire))
                || self.clocks.se.on.load(Ordering::Acquire)
        }

        /// The engine's clock rate.
        pub fn se_rate(&self) -> u64 {
            self.clocks.se.rate.load(Ordering::Acquire)
        }
    }

    /// A QUP whose engine runs protocol `proto`'s firmware, its clocks
    /// off. `model` gives the engine a protocol's behaviour beyond plain
    /// registers; every access first counts against
    /// [`FakeQup::unclocked`] if a clock is off.
    pub fn fake_qup(proto: u32, model: Option<fake::Model>) -> FakeQup {
        let clocks = clocks();
        for gate in &clocks.ahb {
            gate.0.store(false, Ordering::Release);
        }
        clocks.se.on.store(false, Ordering::Release);
        clocks.se.rate.store(SE_RATES[2], Ordering::Release);
        let unclocked = Arc::new(AtomicU32::new(0));

        let wrapper = fake::add(WRAPPER as usize, 0x6000);
        wrapper.set(0x4, 4, u64::from(HW_VERSION));
        let (ahb, count) = (clocks.clone(), unclocked.clone());
        wrapper.set_model(Box::new(move |_, _, _, _| {
            if !ahb.ahb.iter().all(|gate| gate.0.load(Ordering::Acquire)) {
                count.fetch_add(1, Ordering::AcqRel);
            }
            None
        }));

        let engine = fake::add(ENGINE as usize, crate::qcom_geni_se::GENI_SE_SIZE);
        engine.set(GENI_FW_REVISION_RO, 4, u64::from(proto << 8));
        let params = (32 << 24) | (FIFO_DEPTH << 16);
        engine.set(SE_HW_PARAM_0, 4, u64::from(params));
        engine.set(SE_HW_PARAM_1, 4, u64::from(params));
        let (all, count) = (clocks.clone(), unclocked.clone());
        engine.set_model(Box::new(move |region, offset, width, write| {
            let on = all.ahb.iter().all(|gate| gate.0.load(Ordering::Acquire))
                && all.se.on.load(Ordering::Acquire);
            if !on {
                count.fetch_add(1, Ordering::AcqRel);
            }
            model
                .as_ref()
                .and_then(|model| model(region, offset, width, write))
        }));

        FakeQup {
            wrapper,
            engine,
            unclocked,
            clocks,
        }
    }

    /// A tree with a GIC, the clock controller and the QUP wrapper, whose
    /// engine nodes `engines` adds (see [`engine_node`]).
    pub fn tree(engines: impl FnOnce(&mut FdtBuilder)) -> kestrel_core::fdt::Fdt<'static> {
        tree_with_aliases(&[], engines)
    }

    /// [`tree`] with `/aliases`: each a name and a node's path, such as
    /// [`engine_path`]'s.
    pub fn tree_with_aliases(
        aliases: &[(&str, &str)],
        engines: impl FnOnce(&mut FdtBuilder),
    ) -> kestrel_core::fdt::Fdt<'static> {
        build(aliases, false, engines)
    }

    /// [`tree`] with the wrapper behind an IOMMU (`iommus`), so that its
    /// engines can do DMA.
    pub fn tree_with_dma(engines: impl FnOnce(&mut FdtBuilder)) -> kestrel_core::fdt::Fdt<'static> {
        build(&[], true, engines)
    }

    fn build(
        aliases: &[(&str, &str)],
        dma: bool,
        engines: impl FnOnce(&mut FdtBuilder),
    ) -> kestrel_core::fdt::Fdt<'static> {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        if !aliases.is_empty() {
            tree.begin("aliases");
            for (name, path) in aliases {
                tree.strings(name, &[path]);
            }
            tree.end();
        }
        tree.begin("intc");
        tree.strings("compatible", &["arm,gic-v3"]);
        tree.cells("#interrupt-cells", &[3]);
        tree.flag("interrupt-controller");
        tree.cells("phandle", &[GIC_PHANDLE]);
        tree.end();
        tree.begin("clock-controller");
        tree.cells("#clock-cells", &[1]);
        tree.cells("phandle", &[GCC_PHANDLE]);
        tree.end();
        tree.begin(&alloc::format!("geniqup@{WRAPPER:x}"));
        tree.strings("compatible", &["qcom,geni-se-qup"]);
        tree.cells("reg", &[WRAPPER, 0x6000]);
        tree.cells("clocks", &[GCC_PHANDLE, 0, GCC_PHANDLE, 1]);
        tree.strings("clock-names", &["m-ahb", "s-ahb"]);
        if dma {
            tree.cells("iommus", &[SMMU_PHANDLE, 0x3, 0x0]);
        }
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.flag("ranges");
        engines(&mut tree);
        tree.end();
        tree.end();
        tree.finish()
    }

    /// The name of the engine's node for `compatible` (see
    /// [`engine_node`]).
    fn engine_name(compatible: &str) -> String {
        let name = compatible.rsplit(',').next().unwrap_or(compatible);
        alloc::format!("{name}@{ENGINE:x}")
    }

    /// The path of the engine's node for `compatible`.
    pub fn engine_path(compatible: &str) -> String {
        alloc::format!("/geniqup@{WRAPPER:x}/{}", engine_name(compatible))
    }

    /// The engine's node, compatible with `compatible`, with its
    /// registers, clock and interrupt; `extra` adds properties and
    /// children before it is closed.
    pub fn engine_node(
        tree: &mut FdtBuilder,
        compatible: &str,
        extra: impl FnOnce(&mut FdtBuilder),
    ) {
        tree.begin(&engine_name(compatible));
        tree.strings("compatible", &[compatible]);
        tree.cells("reg", &[ENGINE, 0x4000]);
        tree.cells("clocks", &[GCC_PHANDLE, 2]);
        tree.strings("clock-names", &["se"]);
        tree.cells("interrupt-parent", &[GIC_PHANDLE]);
        tree.cells("interrupts", &[0, ENGINE_SPI, 4]);
        extra(tree);
        tree.end();
    }
}
