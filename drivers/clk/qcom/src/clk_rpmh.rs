// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018-2021, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/clk-rpmh.c (GPL-2.0),
// onto kestrel-rfl.

//! Clocks that RPMh controls: the board's crystal (`bi_tcxo`, which most
//! of the chip runs from), the low-noise baseband and RF clocks, and two
//! bus clock managers.
//!
//! Each clock comes in two: the plain one votes for the sleep, wake and
//! active sets; the `_ao` ("active only") one votes only while the
//! processors are up. RPMh keeps a resource on while either votes for
//! it, so the two aggregate their votes.
//!
//! Only the SDM845's table is translated: the OnePlus 6's. The other
//! SoCs' tables, the debugfs and the clock-name helper are left out.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::provider::{
    self, ClkHw, ClkInitData, ClkOps, ClkProvider, ParentData, RateRequest,
};
use kernel::device::{Core, Device};
use kernel::prelude::*;
use kernel::sync::Mutex;
use kernel::{of, platform};
use kestrel_qcom_soc::cmd_db;
use kestrel_qcom_soc::rpmh;
use kestrel_qcom_soc::rpmh_rsc::{BCM_TCS_CMD_VOTE_MASK, RpmhState, TcsCmd, bcm_tcs_cmd};

const CLK_RPMH_ARC_EN_OFFSET: u32 = 0;
const CLK_RPMH_VRM_EN_OFFSET: u32 = 4;

// include/dt-bindings/clock/qcom,rpmh.h
const RPMH_CXO_CLK: usize = 0;
const RPMH_CXO_CLK_A: usize = 1;
const RPMH_LN_BB_CLK2: usize = 2;
const RPMH_LN_BB_CLK2_A: usize = 3;
const RPMH_LN_BB_CLK3: usize = 4;
const RPMH_LN_BB_CLK3_A: usize = 5;
const RPMH_RF_CLK1: usize = 6;
const RPMH_RF_CLK1_A: usize = 7;
const RPMH_RF_CLK2: usize = 8;
const RPMH_RF_CLK2_A: usize = 9;
const RPMH_RF_CLK3: usize = 10;
const RPMH_RF_CLK3_A: usize = 11;
const RPMH_IPA_CLK: usize = 12;
const RPMH_CE_CLK: usize = 15;

/// A bit per RPMh state, as Linux's `BIT(RPMH_*_STATE)`.
const SLEEP: u32 = 1 << 0;
const WAKE_ONLY: u32 = 1 << 1;
const ACTIVE_ONLY: u32 = 1 << 2;

const STATES: [(RpmhState, u32); 3] = [
    (RpmhState::Sleep, SLEEP),
    (RpmhState::WakeOnly, WAKE_ONLY),
    (RpmhState::ActiveOnly, ACTIVE_ONLY),
];

/// The kind of clock.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An ARC or VRM resource switched on and off.
    Plain,
    /// A bus clock manager voting a bandwidth.
    Bcm,
}

/// A clock's description, the static part of Linux's `struct clk_rpmh`.
struct ClkRpmhDesc {
    name: &'static str,
    res_name: &'static str,
    /// The offset of the enable within the resource.
    res_en_offset: u32,
    res_on_val: u32,
    div: u32,
    valid_state_mask: u32,
    /// Its peer (the `_ao` clock of a plain one, and the reverse).
    peer: Option<usize>,
    kind: Kind,
}

/// The changing part of Linux's `struct clk_rpmh`.
#[derive(Default, Clone, Copy)]
struct ClkRpmhState {
    res_addr: u32,
    state: u32,
    aggr_state: u32,
    last_sent_aggr_state: u32,
    unit: u64,
    /// Whether a BCM clock is prepared (Linux asks the framework).
    prepared: bool,
}

const fn arc(
    name: &'static str,
    res_name: &'static str,
    res_on: u32,
    div: u32,
    peer: usize,
    ao: bool,
) -> ClkRpmhDesc {
    ClkRpmhDesc {
        name,
        res_name,
        res_en_offset: CLK_RPMH_ARC_EN_OFFSET,
        res_on_val: res_on,
        div,
        valid_state_mask: if ao {
            WAKE_ONLY | ACTIVE_ONLY
        } else {
            WAKE_ONLY | ACTIVE_ONLY | SLEEP
        },
        peer: Some(peer),
        kind: Kind::Plain,
    }
}

const fn vrm(
    name: &'static str,
    res_name: &'static str,
    div: u32,
    peer: usize,
    ao: bool,
) -> ClkRpmhDesc {
    ClkRpmhDesc {
        name,
        res_name,
        res_en_offset: CLK_RPMH_VRM_EN_OFFSET,
        res_on_val: 1,
        div,
        valid_state_mask: if ao {
            WAKE_ONLY | ACTIVE_ONLY
        } else {
            WAKE_ONLY | ACTIVE_ONLY | SLEEP
        },
        peer: Some(peer),
        kind: Kind::Plain,
    }
}

const fn bcm(name: &'static str, res_name: &'static str) -> ClkRpmhDesc {
    ClkRpmhDesc {
        name,
        res_name,
        res_en_offset: 0,
        res_on_val: 0,
        div: 1,
        valid_state_mask: ACTIVE_ONLY,
        peer: None,
        kind: Kind::Bcm,
    }
}

/// `sdm845_rpmh_clocks`, by the device tree's clock index.
static SDM845_RPMH_CLOCKS: [Option<ClkRpmhDesc>; 16] = {
    let mut clocks = [const { None }; 16];
    clocks[RPMH_CXO_CLK] = Some(arc("bi_tcxo", "xo.lvl", 0x3, 2, RPMH_CXO_CLK_A, false));
    clocks[RPMH_CXO_CLK_A] = Some(arc("bi_tcxo_ao", "xo.lvl", 0x3, 2, RPMH_CXO_CLK, true));
    clocks[RPMH_LN_BB_CLK2] = Some(vrm("ln_bb_clk2", "lnbclka2", 2, RPMH_LN_BB_CLK2_A, false));
    clocks[RPMH_LN_BB_CLK2_A] = Some(vrm("ln_bb_clk2_ao", "lnbclka2", 2, RPMH_LN_BB_CLK2, true));
    clocks[RPMH_LN_BB_CLK3] = Some(vrm("ln_bb_clk3", "lnbclka3", 2, RPMH_LN_BB_CLK3_A, false));
    clocks[RPMH_LN_BB_CLK3_A] = Some(vrm("ln_bb_clk3_ao", "lnbclka3", 2, RPMH_LN_BB_CLK3, true));
    clocks[RPMH_RF_CLK1] = Some(vrm("rf_clk1", "rfclka1", 1, RPMH_RF_CLK1_A, false));
    clocks[RPMH_RF_CLK1_A] = Some(vrm("rf_clk1_ao", "rfclka1", 1, RPMH_RF_CLK1, true));
    clocks[RPMH_RF_CLK2] = Some(vrm("rf_clk2", "rfclka2", 1, RPMH_RF_CLK2_A, false));
    clocks[RPMH_RF_CLK2_A] = Some(vrm("rf_clk2_ao", "rfclka2", 1, RPMH_RF_CLK2, true));
    clocks[RPMH_RF_CLK3] = Some(vrm("rf_clk3", "rfclka3", 1, RPMH_RF_CLK3_A, false));
    clocks[RPMH_RF_CLK3_A] = Some(vrm("rf_clk3_ao", "rfclka3", 1, RPMH_RF_CLK3, true));
    clocks[RPMH_IPA_CLK] = Some(bcm("ipa", "IP0"));
    clocks[RPMH_CE_CLK] = Some(bcm("ce", "CE0"));
    clocks
};

/// Every clock of a provider, under Linux's `rpmh_clk_lock`: a clock's
/// votes change its peer's.
struct Shared {
    dev: Device,
    descs: &'static [Option<ClkRpmhDesc>],
    states: Mutex<Vec<ClkRpmhState>>,
}

/// One clock, as the clock framework sees it.
struct ClkRpmh {
    shared: Arc<Shared>,
    index: usize,
}

impl ClkRpmh {
    fn desc(&self) -> &'static ClkRpmhDesc {
        self.shared.descs[self.index]
            .as_ref()
            .expect("only described clocks are registered")
    }

    fn send(&self, state: RpmhState, cmd: TcsCmd, wait: bool) -> Result {
        let cmd = [cmd];
        if wait {
            rpmh::rpmh_write(&self.shared.dev, state, &cmd)
        } else {
            rpmh::rpmh_write_async(&self.shared.dev, state, &cmd)
        }
    }

    fn send_aggregate_command(&self, states: &mut [ClkRpmhState]) -> Result {
        let desc = self.desc();
        let c = states[self.index];
        let mut cmd = TcsCmd {
            addr: c.res_addr,
            data: 0,
            wait: false,
        };
        let cmd_state = c.aggr_state;
        let on_val = desc.res_on_val;

        for (state, bit) in STATES {
            let has_state_changed = (c.last_sent_aggr_state & bit) != (c.aggr_state & bit);
            if has_state_changed {
                if cmd_state & bit != 0 {
                    cmd.data = on_val;
                }

                let wait = cmd_state != 0 && state == RpmhState::ActiveOnly;
                if let Err(error) = self.send(state, cmd, wait) {
                    let which = match state {
                        RpmhState::Sleep => "sleep",
                        RpmhState::WakeOnly => "wake",
                        RpmhState::ActiveOnly => "active",
                    };
                    dev_err!(
                        &self.shared.dev,
                        "set {} state of {} failed: ({:?})\n",
                        which,
                        desc.res_name,
                        error
                    );
                    return Err(error);
                }
            }
        }

        states[self.index].last_sent_aggr_state = c.aggr_state;
        if let Some(peer) = desc.peer {
            states[peer].last_sent_aggr_state = c.aggr_state;
        }
        Ok(())
    }

    /// Update state and aggregate state values based on enable value.
    fn aggregate_state_send_command(&self, enable: bool) -> Result {
        let desc = self.desc();
        let mut states = self.shared.states.lock();
        let peer_state = desc.peer.map_or(0, |peer| states[peer].state);
        states[self.index].state = if enable { desc.valid_state_mask } else { 0 };
        let aggr_state = states[self.index].state | peer_state;
        states[self.index].aggr_state = aggr_state;
        if let Some(peer) = desc.peer {
            states[peer].aggr_state = aggr_state;
        }

        let result = self.send_aggregate_command(&mut states);
        if result.is_err() {
            states[self.index].state = if enable { 0 } else { desc.valid_state_mask };
            pr_warn!(
                "clk: {} failed to {}\n",
                desc.res_name,
                if enable { "enable" } else { "disable" }
            );
        }
        result
    }

    fn bcm_send_cmd(&self, enable: bool) -> Result {
        let desc = self.desc();
        let mut states = self.shared.states.lock();
        let c = states[self.index];

        let cmd_state = if enable { c.aggr_state.max(1) } else { 0 }.min(BCM_TCS_CMD_VOTE_MASK);

        if c.last_sent_aggr_state != cmd_state {
            let cmd = TcsCmd {
                addr: c.res_addr,
                data: bcm_tcs_cmd(true, enable, 0, cmd_state),
                wait: false,
            };

            // Send only an active only state request. RPMh continues to
            // use the active state when we're in sleep/wake state as long
            // as the sleep/wake state has never been set.
            match self.send(RpmhState::ActiveOnly, cmd, enable) {
                Err(error) => {
                    dev_err!(
                        &self.shared.dev,
                        "set active state of {} failed: ({:?})\n",
                        desc.res_name,
                        error
                    );
                    return Err(error);
                }
                Ok(()) => states[self.index].last_sent_aggr_state = cmd_state,
            }
        }
        Ok(())
    }
}

impl ClkOps for ClkRpmh {
    fn prepare(&self) -> Result {
        match self.desc().kind {
            Kind::Plain => self.aggregate_state_send_command(true),
            Kind::Bcm => {
                self.bcm_send_cmd(true)?;
                self.shared.states.lock()[self.index].prepared = true;
                Ok(())
            }
        }
    }

    fn unprepare(&self) {
        let _ = match self.desc().kind {
            Kind::Plain => self.aggregate_state_send_command(false),
            Kind::Bcm => {
                self.shared.states.lock()[self.index].prepared = false;
                self.bcm_send_cmd(false)
            }
        };
    }

    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        match self.desc().kind {
            // RPMh clocks have a fixed rate. Return static rate.
            Kind::Plain => parent_rate / u64::from(self.desc().div),
            Kind::Bcm => {
                let state = self.shared.states.lock()[self.index];
                u64::from(state.aggr_state) * state.unit
            }
        }
    }

    fn determine_rate(&self, request: &mut RateRequest, flags: u32, current: u64) -> Result {
        match self.desc().kind {
            Kind::Plain => {
                provider::determine_rate_default(request, flags, current);
                Ok(())
            }
            // clk_determine_rate_noop: any rate goes.
            Kind::Bcm => Ok(()),
        }
    }

    fn set_rate(&self, rate: u64, _parent_rate: u64) -> Result {
        if self.desc().kind != Kind::Bcm {
            return Ok(());
        }
        let prepared = {
            let mut states = self.shared.states.lock();
            let unit = states[self.index].unit.max(1);
            states[self.index].aggr_state = (rate / unit) as u32;
            states[self.index].prepared
        };
        // Since any non-zero value sent to hw would result in enabling the
        // clock, only send the value if the clock has already been
        // prepared.
        if prepared {
            let _ = self.bcm_send_cmd(true);
        }
        Ok(())
    }
}

/// The provider: the clocks by index.
struct Provider {
    clocks: Vec<Option<ClkHw>>,
}

impl ClkProvider for Provider {
    fn get(&self, args: &[u64]) -> Result<ClkHw> {
        let idx = *args.first().ok_or(EINVAL)? as usize;
        match self.clocks.get(idx) {
            Some(Some(hw)) => Ok(hw.clone()),
            _ => {
                pr_err!("of_clk_rpmh_hw_get: invalid index {}\n", idx);
                Err(EINVAL)
            }
        }
    }
}

/// What the driver keeps while bound: its clocks and provider, removed
/// at unbind as Linux's `devm_` registrations are.
struct ClkRpmhData {
    node: kernel::device::property::FwNode,
    clocks: Vec<ClkHw>,
}

impl Drop for ClkRpmhData {
    fn drop(&mut self) {
        provider::del_provider(&self.node);
        for hw in &self.clocks {
            provider::unregister(hw);
        }
    }
}

struct ClkRpmhDriver;

kernel::of_device_table!(
    CLK_RPMH_MATCH_TABLE,
    &'static [Option<ClkRpmhDesc>],
    [(
        of::DeviceId::new(c"qcom,sdm845-rpmh-clk"),
        &SDM845_RPMH_CLOCKS as &[Option<ClkRpmhDesc>]
    )]
);

impl platform::Driver for ClkRpmhDriver {
    type IdInfo = &'static [Option<ClkRpmhDesc>];
    type Data<'bound> = ClkRpmhData;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&CLK_RPMH_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<ClkRpmhData, Error> + 'bound {
        let dev = pdev.as_ref();
        let descs: &'static [Option<ClkRpmhDesc>] = id_info.ok_or(ENODEV)?;
        let node = dev.fwnode().ok_or(ENODEV)?.clone();
        cmd_db::cmd_db_ready()?;

        let mut states = Vec::new();
        states.resize(descs.len(), ClkRpmhState::default());
        let mut present = Vec::new();
        for (i, desc) in descs.iter().enumerate() {
            let Some(desc) = desc else {
                present.push(false);
                continue;
            };
            let res_addr = cmd_db::cmd_db_read_addr(desc.res_name);
            if res_addr == 0 {
                present.push(false);
                if desc.res_en_offset == CLK_RPMH_VRM_EN_OFFSET {
                    continue;
                }
                dev_err!(dev, "missing RPMh resource address for {}\n", desc.res_name);
                return Err(ENODEV);
            }

            let data = cmd_db::cmd_db_read_aux_data(desc.res_name).inspect_err(|error| {
                dev_err!(
                    dev,
                    "error reading RPMh aux data for {} ({:?})\n",
                    desc.res_name,
                    error
                );
            })?;

            // struct bcm_db { __le32 unit; __le16 width; u8 vcd; u8 reserved; }:
            // convert unit from Khz to Hz.
            if data.len() == 8 {
                let unit = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                states[i].unit = u64::from(unit) * 1000;
            }

            states[i].res_addr = desc.res_en_offset + res_addr;
            present.push(true);
        }

        let shared = Arc::new(Shared {
            dev: (**dev).clone(),
            descs,
            states: kernel::sync::Mutex::__new(states),
        });

        let mut data = ClkRpmhData {
            node: node.clone(),
            clocks: Vec::new(),
        };
        let mut by_index = Vec::new();
        for (index, desc) in descs.iter().enumerate() {
            let (Some(desc), true) = (desc, present[index]) else {
                by_index.push(None);
                continue;
            };
            let parents = match desc.kind {
                Kind::Plain => Vec::from([ParentData::fw_name("xo", "xo_board")]),
                Kind::Bcm => Vec::new(),
            };
            let init = ClkInitData {
                name: CString::try_from_str(desc.name)?,
                parents,
                flags: 0,
            };
            let hw = provider::register(
                Some(&node),
                init,
                Arc::new(ClkRpmh {
                    shared: shared.clone(),
                    index,
                }),
            )
            .inspect_err(|_| {
                dev_err!(dev, "failed to register {}\n", desc.name);
            })?;
            data.clocks.push(hw.clone());
            by_index.push(Some(hw));
        }

        provider::add_hw_provider(&node, Arc::new(Provider { clocks: by_index }));
        dev_dbg!(dev, "Registered RPMh clocks\n");
        Ok(data)
    }
}

kernel::module_platform_driver! {
    type: ClkRpmhDriver,
    name: "clk-rpmh",
    authors: ["The Linux Foundation"],
    description: "QCOM RPMh Clock Driver",
    license: "GPL v2",
}
