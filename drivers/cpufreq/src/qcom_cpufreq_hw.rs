// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018, The Linux Foundation. All rights reserved.
// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.

// Translated (in part) from Linux 7.3.5's
// drivers/cpufreq/qcom-cpufreq-hw.c (GPL-2.0), onto kestrel-rfl.

//! The Qualcomm CPUFreq hardware (OSM on SDM845, EPSS on later chips):
//! the boot firmware fills a lookup table (LUT) per frequency domain with
//! the frequencies and voltages the domain's CPUs may run at, and the
//! hardware switches to a row of it when the kernel writes the row's
//! index to the domain's performance state register. The driver reads
//! the LUT into each policy's frequency table, writes the index, and
//! offers each domain's frequency as a clock (`clocks = <&cpufreq_hw 0>`
//! in the CPU nodes).
//!
//! The driver writes nothing but the performance state register (and,
//! with per-core DCVS, its copies for the domain's other CPUs), and only
//! with the index of a row of the frequency table it read: never the LUT,
//! the enable register or the DCVS control.
//!
//! Left out: the LMh throttling interrupt (its interrupt controller is
//! the LMh driver, which works through SCM calls Kestrel does not make,
//! and the scheduler has no hardware pressure for it to feed), so the
//! current frequency is the one asked for rather than the throttled one;
//! interconnect bandwidth votes (there is no interconnect framework yet:
//! switching to an OPP sets nothing more than its clock, which this
//! driver provides); the energy model; and software boost.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kernel::clk::Hertz;
use kernel::clk::provider::{self, ClkHw, ClkInitData, ClkOps, OneCell, RateRequest};
use kernel::cpu::CpuId;
use kernel::cpufreq::{
    self, ENTRY_INVALID, Policy, PolicyData, TABLE_END, TableBox, TableBuilder, TableIndex,
};
use kernel::device::Core;
use kernel::device::property::{FwNode, NArgs};
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::opp;
use kernel::prelude::*;
use kernel::str::CString;
use kernel::sync::ARef;
use kernel::sync::SpinLock;
use kernel::{of, platform};

const LUT_MAX_ENTRIES: u32 = 40;
const LUT_SRC_SHIFT: u32 = 30;
const LUT_L_VAL_MASK: u32 = 0xff;
const LUT_CORE_COUNT_SHIFT: u32 = 16;
const LUT_CORE_COUNT_MASK: u32 = 0x7;
const LUT_VOLT_MASK: u32 = 0xfff;
const CLK_HW_DIV: u64 = 2;
const LUT_TURBO_IND: u32 = 1;

const MAX_FREQ_DOMAINS: u32 = 4;

/// Where a chip has its registers (`struct qcom_cpufreq_soc_data`).
pub(crate) struct SocData {
    pub(crate) reg_enable: usize,
    pub(crate) reg_dcvs_ctrl: usize,
    pub(crate) reg_freq_lut: usize,
    pub(crate) reg_volt_lut: usize,
    pub(crate) reg_perf_state: usize,
    pub(crate) lut_max_entries: u32,
    pub(crate) lut_row_size: usize,
}

pub(crate) static QCOM_SOC_DATA: SocData = SocData {
    reg_enable: 0x0,
    reg_dcvs_ctrl: 0xbc,
    reg_freq_lut: 0x110,
    reg_volt_lut: 0x114,
    reg_perf_state: 0x920,
    lut_row_size: 32,
    lut_max_entries: LUT_MAX_ENTRIES,
};

static EPSS_SOC_DATA: SocData = SocData {
    reg_enable: 0x0,
    reg_dcvs_ctrl: 0xb0,
    reg_freq_lut: 0x100,
    reg_volt_lut: 0x200,
    reg_perf_state: 0x320,
    lut_row_size: 4,
    lut_max_entries: LUT_MAX_ENTRIES,
};

static SHIKRA_EPSS_SOC_DATA: SocData = SocData {
    reg_enable: 0x0,
    reg_dcvs_ctrl: 0xb0,
    reg_freq_lut: 0x100,
    reg_volt_lut: 0x200,
    reg_perf_state: 0x320,
    lut_row_size: 4,
    lut_max_entries: 12,
};

/// A frequency domain (`struct qcom_cpufreq_data`).
struct Domain {
    base: DevresIoMem,
    soc: &'static SocData,
    /// The frequency of each LUT row while a policy has the domain, in
    /// kHz, as the policy's table has them (`ENTRY_INVALID`, `TABLE_END`,
    /// and 0 past the end): `policy->freq_table` for `get` and the clock.
    freqs: SpinLock<Vec<u32>>,
}

impl Domain {
    fn read(&self, offset: usize) -> Result<u32> {
        let io = self.base.try_access().ok_or(ENXIO)?;
        (&*io).try_read32(offset)
    }

    /// Ask for LUT row `index` on the domain's CPUs (`target_index`,
    /// `fast_switch`). The one register the driver writes.
    fn set_perf_state(&self, index: u32, per_core: bool, cpus: u32) -> Result {
        let io = self.base.try_access().ok_or(ENXIO)?;
        (&*io).try_write32(index, self.soc.reg_perf_state)?;
        if per_core {
            for cpu in 1..cpus as usize {
                (&*io).try_write32(index, self.soc.reg_perf_state + cpu * 4)?;
            }
        }
        Ok(())
    }

    /// `qcom_cpufreq_get_freq`: the frequency of the row asked for, in
    /// kHz; 0 while no policy has the domain.
    fn get_freq(&self) -> u32 {
        let freqs = self.freqs.lock();
        if freqs.is_empty() {
            return 0;
        }
        let Ok(index) = self.read(self.soc.reg_perf_state) else {
            return 0;
        };
        let index = index.min(self.soc.lut_max_entries - 1);
        freqs.get(index as usize).copied().unwrap_or(0)
    }
}

/// What the probe found, for the policies' callbacks: Linux's
/// `qcom_cpufreq` and `cpufreq_get_driver_data()`.
struct Hw {
    soc: &'static SocData,
    /// Hz.
    xo_rate: u64,
    cpu_hw_rate: u64,
    domains: Vec<Arc<Domain>>,
}

static HW: SpinLock<Option<Arc<Hw>>> = SpinLock::__new(None);

fn hw() -> Result<Arc<Hw>> {
    HW.lock().clone().ok_or(ENODEV)
}

/// A domain's frequency as a clock (`qcom_cpufreq_hw_clk_ops`).
struct CpuClk(Arc<Domain>);

impl ClkOps for CpuClk {
    fn recalc_rate(&self, _parent_rate: u64) -> u64 {
        u64::from(self.0.get_freq()) * 1000
    }

    /// The rate it is at: the clock cannot tell which rate is closest to
    /// the one asked for, and `clk_set_rate` needs an answer.
    fn determine_rate(&self, request: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        request.rate = self.recalc_rate(0);
        Ok(())
    }
}

/// What a policy keeps.
pub(crate) struct PolicyState {
    domain: Arc<Domain>,
    table: TableBox,
    per_core_dcvs: bool,
    /// The CPUs' OPPs: those of the device tree (with the LUT's voltages)
    /// if it has a table, else ones added from the LUT. Dropped at `exit`.
    _of_table: Option<opp::Table>,
    _tokens: Vec<opp::Token>,
    /// The CPUs' OPP table.
    opps: opp::Table,
    /// `icc_scaling_enabled`: the device tree has an OPP table, whose OPPs
    /// are set at each switch.
    icc_scaling: bool,
}

/// `qcom_cpufreq_update_opp`: the LUT's voltage for `freq` (kHz) on the
/// device tree's OPP, which is then enabled; or, without a table, a new
/// OPP.
fn update_opp(
    cpu_dev: &ARef<kernel::device::Device>,
    of_table: Option<&opp::Table>,
    tokens: &mut Vec<opp::Token>,
    freq: u32,
    volt: u32,
) -> Result {
    let freq_hz = Hertz::from_khz(freq.into());
    let volt = opp::MicroVolt(volt.into());
    match of_table {
        None => {
            tokens.push(opp::Data::new(freq_hz, volt, 0, false).add_opp(cpu_dev)?);
            Ok(())
        }
        Some(table) => {
            if let Err(error) = table.adjust_voltage(freq_hz, volt, volt, volt) {
                dev_err!(cpu_dev.as_ref(), "Voltage update failed freq={freq}\n");
                return Err(error);
            }
            table.enable_opp(freq_hz)
        }
    }
}

/// One LUT row (`qcom_cpufreq_hw_read_lut`'s fields).
struct Row {
    /// kHz.
    freq: u32,
    core_count: u32,
    /// µV.
    volt: u32,
}

fn read_row(hw: &Hw, domain: &Domain, i: u32) -> Result<Row> {
    let row = i as usize * hw.soc.lut_row_size;
    let data = domain.read(hw.soc.reg_freq_lut + row)?;
    let src = data >> LUT_SRC_SHIFT;
    let lval = data & LUT_L_VAL_MASK;
    let core_count = (data >> LUT_CORE_COUNT_SHIFT) & LUT_CORE_COUNT_MASK;
    let volt = (domain.read(hw.soc.reg_volt_lut + row)? & LUT_VOLT_MASK) * 1000;
    let freq = if src != 0 {
        hw.xo_rate * u64::from(lval) / 1000
    } else {
        hw.cpu_hw_rate / 1000
    };
    Ok(Row {
        freq: u32::try_from(freq).map_err(|_| EINVAL)?,
        core_count,
        volt,
    })
}

/// `qcom_cpufreq_hw_read_lut`: the policy's frequency table from the
/// domain's LUT, cross-checked against the device tree's OPPs if there
/// are any.
fn read_lut(
    hw: &Hw,
    domain: &Domain,
    cpu_dev: &ARef<kernel::device::Device>,
    policy: &mut Policy,
) -> Result<Lut> {
    let max = hw.soc.lut_max_entries;
    let mut table = vec![0u32; max as usize + 1];
    let mut tokens = Vec::new();

    let of_table = match opp::Table::from_of(cpu_dev, 0) {
        Ok(of_table) => {
            // Disable all OPPs, and cross-validate them against the LUT
            // below.
            let mut rate = 0;
            while let Ok(found) =
                of_table.opp_from_freq(Hertz(rate), Some(true), None, opp::SearchType::Ceil)
            {
                rate = found.freq(None).as_hz();
                of_table.disable_opp(Hertz(rate))?;
                rate += 1;
            }
            Some(of_table)
        }
        Err(error) if error == ENODEV => {
            policy.set_fast_switch_possible(true);
            None
        }
        Err(error) => {
            dev_err!(cpu_dev.as_ref(), "Invalid opp table in device tree\n");
            return Err(error);
        }
    };

    let mut boost = None;
    let mut prev_freq = 0;
    let mut i = 0;
    while i < max {
        let Row {
            freq,
            core_count,
            volt,
        } = read_row(hw, domain, i)?;
        let slot = i as usize;
        if freq != prev_freq && core_count != LUT_TURBO_IND {
            if update_opp(cpu_dev, of_table.as_ref(), &mut tokens, freq, volt).is_ok() {
                table[slot] = freq;
            } else {
                dev_warn!(cpu_dev.as_ref(), "failed to update OPP for freq={freq}\n");
                table[slot] = ENTRY_INVALID;
            }
        } else if core_count == LUT_TURBO_IND {
            table[slot] = ENTRY_INVALID;
        }

        // Two of the same frequencies with the same core counts means
        // end of table.
        if i > 0 && prev_freq == freq {
            // Only treat the last frequency that might be a boost as the
            // boost frequency.
            if table[slot - 1] == ENTRY_INVALID {
                if update_opp(cpu_dev, of_table.as_ref(), &mut tokens, prev_freq, volt).is_ok() {
                    table[slot - 1] = prev_freq;
                    boost = Some(slot - 1);
                } else {
                    dev_warn!(cpu_dev.as_ref(), "failed to update OPP for freq={freq}\n");
                }
            }
            break;
        }
        prev_freq = freq;
        i += 1;
    }
    table[i as usize] = TABLE_END;
    Ok(Lut {
        rows: table,
        boost,
        of_table,
        tokens,
    })
}

/// What [`read_lut`] found: each row's frequency (kHz) as Linux's table
/// has it, which row is the boost frequency, and the OPPs.
struct Lut {
    rows: Vec<u32>,
    boost: Option<usize>,
    of_table: Option<opp::Table>,
    tokens: Vec<opp::Token>,
}

/// The policy's table from [`read_lut`]'s rows, up to the end, the row
/// `boost` flagged as a boost frequency.
fn build_table(rows: &[u32], boost: Option<usize>) -> Result<TableBox> {
    let mut builder = TableBuilder::new();
    for (index, &row) in rows.iter().enumerate() {
        match row {
            TABLE_END => break,
            // A row Linux leaves at 0 (a first row of 0 kHz): no frequency.
            ENTRY_INVALID | 0 => builder.add_invalid(0, 0)?,
            freq => {
                let flags = if boost == Some(index) {
                    cpufreq::BOOST_FREQ
                } else {
                    0
                };
                builder.add(Hertz::from_khz(freq.into()), flags, 0)?
            }
        }
    }
    builder.to_table()
}

/// The frequency domain CPU `cpu` is in, from its `qcom,freq-domain`.
fn freq_domain(cpu: CpuId) -> Result<u64> {
    let cpu_dev = kernel::cpu::from_cpu(cpu)?;
    let node = cpu_dev.fwnode().ok_or(EINVAL)?;
    let args = node.property_get_reference_args(
        c"qcom,freq-domain",
        NArgs::Prop(c"#freq-domain-cells"),
        0,
    )?;
    args.as_slice().first().copied().ok_or(EINVAL)
}

/// `qcom_get_related_cpus`: the CPUs in domain `index`.
fn related_cpus(index: u64, policy: &mut Policy) {
    for cpu in 0..kernel::cpu::nr_cpu_ids() {
        let Some(cpu) = CpuId::from_u32(cpu) else {
            continue;
        };
        if freq_domain(cpu).is_ok_and(|domain| domain == index) {
            policy.cpus().set(cpu);
        }
    }
}

pub(crate) struct QcomCpufreqHw;

#[vtable]
impl cpufreq::Driver for QcomCpufreqHw {
    const NAME: &'static CStr = c"qcom-cpufreq-hw";
    const FLAGS: u16 = cpufreq::flags::NEED_INITIAL_FREQ_CHECK
        | cpufreq::flags::HAVE_GOVERNOR_PER_POLICY
        | cpufreq::flags::IS_COOLING_DEV;
    const BOOST_ENABLED: bool = false;
    type PData = kernel::sync::Arc<PolicyState>;

    /// `qcom_cpufreq_hw_cpu_init`.
    fn init(policy: &mut Policy) -> Result<Self::PData> {
        let hw = hw()?;
        let cpu = policy.cpu();
        let cpu_dev = match kernel::cpu::from_cpu(cpu) {
            Ok(cpu_dev) => ARef::from(cpu_dev),
            Err(_) => {
                pr_err!(
                    "qcom_cpufreq_hw_cpu_init: failed to get cpu{} device\n",
                    cpu.as_u32()
                );
                return Err(ENODEV);
            }
        };
        let index = freq_domain(cpu)?;
        let domain = hw
            .domains
            .get(usize::try_from(index).map_err(|_| EINVAL)?)
            .ok_or(EINVAL)?
            .clone();

        // The hardware should be enabled to proceed.
        if domain.read(hw.soc.reg_enable)? & 0x1 == 0 {
            pr_err!("qcom-cpufreq-hw: Domain-{index} cpufreq hardware not enabled\n");
            return Err(ENODEV);
        }
        let per_core_dcvs = domain.read(hw.soc.reg_dcvs_ctrl)? & 0x1 != 0;

        related_cpus(index, policy);
        policy.set_dvfs_possible_from_any_cpu(true);

        let lut = match read_lut(&hw, &domain, &cpu_dev, policy) {
            Ok(lut) => lut,
            Err(error) => {
                pr_err!("qcom-cpufreq-hw: Domain-{index} failed to read LUT\n");
                return Err(error);
            }
        };
        let table = build_table(&lut.rows, lut.boost)?;
        policy.set_freq_table(&table);
        let mut opps = opp::Table::from_dev(&cpu_dev)?;
        let mut cpus = *policy.cpus();
        opps.set_sharing_cpus(&mut cpus)?;
        if opps.opp_count()? == 0 {
            dev_err!(cpu_dev.as_ref(), "Failed to add OPPs\n");
            return Err(ENODEV);
        }
        *domain.freqs.lock() = lut.rows;

        Ok(kernel::sync::Arc::new(
            PolicyState {
                domain,
                table,
                per_core_dcvs,
                icc_scaling: lut.of_table.is_some(),
                _of_table: lut.of_table,
                _tokens: lut.tokens,
                opps,
            },
            GFP_KERNEL,
        )?)
    }

    /// `qcom_cpufreq_hw_cpu_exit`: the OPPs go with the policy's data.
    fn exit(_policy: &mut Policy, data: Option<Self::PData>) -> Result {
        if let Some(data) = data {
            data.domain.freqs.lock().clear();
        }
        Ok(())
    }

    fn verify(data: &mut PolicyData) -> Result {
        data.generic_verify()
    }

    /// `qcom_cpufreq_hw_target_index`.
    fn target_index(policy: &mut Policy, index: TableIndex) -> Result {
        let cpus = policy.related_cpus().weight();
        let state = policy.data::<Self::PData>().ok_or(EINVAL)?;
        // Only rows of the table read from the LUT.
        let freq = state.table.freq(index)?;
        let row = u32::try_from(usize::from(index)).map_err(|_| EINVAL)?;
        state
            .domain
            .set_perf_state(row, state.per_core_dcvs, cpus)?;
        // `qcom_cpufreq_set_bw`, whose result Linux ignores too.
        if state.icc_scaling
            && let Ok(opp) =
                state
                    .opps
                    .opp_from_freq(freq, Some(true), None, opp::SearchType::Exact)
        {
            let _ = state.opps.set_opp(&opp);
        }
        Ok(())
    }

    /// `qcom_cpufreq_hw_get`, without the LMh: the frequency asked for.
    fn get(policy: &mut Policy) -> Result<u32> {
        let state = policy.data::<Self::PData>().ok_or(EINVAL)?;
        Ok(state.domain.get_freq())
    }

    /// `qcom_cpufreq_hw_fast_switch`: to the row the core resolved.
    fn fast_switch(policy: &mut Policy, _target_freq: u32) -> u32 {
        let cpus = policy.related_cpus().weight();
        let Some(index) = policy.cached_resolved_idx() else {
            return 0;
        };
        let Some(state) = policy.data::<Self::PData>() else {
            return 0;
        };
        let Ok(freq) = state.table.freq(index) else {
            return 0;
        };
        let Ok(row) = u32::try_from(usize::from(index)) else {
            return 0;
        };
        if state
            .domain
            .set_perf_state(row, state.per_core_dcvs, cpus)
            .is_err()
        {
            return 0;
        }
        (freq.as_hz() / 1000) as u32
    }
}

/// What the driver keeps while bound. The cpufreq driver goes first, as
/// Linux's `remove` unregisters it before the devm resources go.
struct CpufreqHw {
    registration: Option<cpufreq::Registration<QcomCpufreqHw>>,
    node: FwNode,
    clocks: Vec<ClkHw>,
}

impl Drop for CpufreqHw {
    /// `qcom_cpufreq_hw_driver_remove`, then the clocks.
    fn drop(&mut self) {
        drop(self.registration.take());
        provider::del_provider(&self.node);
        for clock in &self.clocks {
            provider::unregister(clock);
        }
        *HW.lock() = None;
    }
}

struct QcomCpufreqHwDriver;

kernel::of_device_table!(
    QCOM_CPUFREQ_HW_MATCH,
    <QcomCpufreqHwDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c"qcom,cpufreq-hw"), &QCOM_SOC_DATA),
        (of::DeviceId::new(c"qcom,cpufreq-epss"), &EPSS_SOC_DATA),
        (
            of::DeviceId::new(c"qcom,shikra-epss"),
            &SHIKRA_EPSS_SOC_DATA
        ),
    ]
);

impl platform::Driver for QcomCpufreqHwDriver {
    type IdInfo = &'static SocData;
    type Data<'bound> = CpufreqHw;
    const OF_ID_TABLE: Option<of::IdTable<&'static SocData>> = Some(&QCOM_CPUFREQ_HW_MATCH);

    /// `qcom_cpufreq_hw_driver_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound &'static SocData>,
    ) -> impl PinInit<CpufreqHw, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?.clone();

        let xo_rate = kernel::clk::Clk::get(dev, Some(c"xo"))?.rate().as_hz();
        let alternate = kernel::clk::Clk::get(dev, Some(c"alternate"))?.rate();
        let cpu_hw_rate = alternate.as_hz() / CLK_HW_DIV;

        if kernel::cpu::from_cpu(CpuId::from_u32(0).ok_or(EINVAL)?).is_err() {
            return Err(EPROBE_DEFER);
        }

        let mut num_domains = 0;
        while num_domains < MAX_FREQ_DOMAINS && pdev.io_request_by_index(num_domains).is_some() {
            num_domains += 1;
        }
        let soc: &'static SocData = id_info.copied().ok_or(ENODEV)?;

        let mut domains = Vec::new();
        let mut clocks = Vec::new();
        for i in 0..num_domains {
            let base = match pdev.io_request_by_index(i).ok_or(EINVAL)?.iomap() {
                Ok(base) => base.into_devres()?,
                Err(error) => {
                    dev_err!(dev, "Failed to map resource index {i}\n");
                    return Err(error);
                }
            };
            let domain = Arc::new(Domain {
                base,
                soc,
                freqs: SpinLock::__new(Vec::new()),
            });
            // A CPU clock for each frequency domain.
            let init = ClkInitData {
                name: CString::try_from_fmt(format_args!("qcom_cpufreq{i}"))?,
                parents: Vec::new(),
                flags: provider::flags::CLK_GET_RATE_NOCACHE,
            };
            match provider::register(Some(&node), init, Arc::new(CpuClk(domain.clone()))) {
                Ok(hw) => clocks.push(hw),
                Err(error) => {
                    dev_err!(dev, "Failed to register clock {i}: {error:?}\n");
                    for clock in &clocks {
                        provider::unregister(clock);
                    }
                    return Err(error);
                }
            }
            domains.push(domain);
        }
        provider::add_hw_provider(
            &node,
            Arc::new(OneCell(clocks.iter().cloned().map(Some).collect())),
        );

        *HW.lock() = Some(Arc::new(Hw {
            soc,
            xo_rate,
            cpu_hw_rate,
            domains,
        }));
        let mut hw = CpufreqHw {
            registration: None,
            node,
            clocks,
        };
        match cpufreq::Registration::<QcomCpufreqHw>::new() {
            Ok(registration) => hw.registration = Some(registration),
            Err(error) => {
                dev_err!(dev, "CPUFreq HW driver failed to register\n");
                return Err(error);
            }
        }
        for i in 0..num_domains as usize {
            if let Some(freqs) = hw_domain_freqs(i) {
                dev_info!(dev, "domain {i} (MHz): {freqs}\n");
            }
        }
        Ok(hw)
    }
}

/// Domain `index`'s valid frequencies in MHz, for the probe's message.
fn hw_domain_freqs(index: usize) -> Option<alloc::string::String> {
    let hw = hw().ok()?;
    let freqs = hw.domains.get(index)?.freqs.lock();
    let mut text = alloc::string::String::new();
    for &freq in freqs.iter() {
        match freq {
            TABLE_END => break,
            ENTRY_INVALID | 0 => continue,
            freq => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&format!("{}.{}", freq / 1000, freq % 1000 / 100));
            }
        }
    }
    Some(text)
}

kernel::module_platform_driver! {
    type: QcomCpufreqHwDriver,
    name: "qcom-cpufreq-hw",
    authors: ["The Linux Foundation"],
    description: "QCOM CPUFREQ HW Driver",
    license: "GPL v2",
}
