// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/pmdomain/qcom/rpmhpd.c (GPL-2.0),
// onto kestrel-rfl.

//! RPMh power domains: the chip's shared power rails (CX, MX and the
//! others), which RPMh runs at the highest level ("corner") anyone votes
//! for.
//!
//! Each domain's levels come from Command DB. Some domains have an
//! "active only" peer that votes only while the processors are up; a
//! domain and its peer aggregate their votes.
//!
//! Until `sync_state` (once every device whose node uses the domains has
//! a driver), a domain that is switched on is voted to its highest level,
//! for the devices the boot loader left running that have no driver yet.
//! Then each domain drops to what its consumers vote for, or off. Only the
//! SDM845's table is translated.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::{Core, Device};
use kernel::pm_domain::{self, GenericPmDomain, PowerDomainOps};
use kernel::prelude::*;
use kernel::sync::Mutex;
use kernel::{of, platform};
use kestrel_qcom_soc::cmd_db;
use kestrel_qcom_soc::rpmh;
use kestrel_qcom_soc::rpmh_rsc::{RpmhState, TcsCmd};

const RPMH_ARC_MAX_LEVELS: usize = 32;

// include/dt-bindings/power/qcom,rpmhpd.h
const RPMH_REGULATOR_LEVEL_RETENTION: u32 = 16;
const SDM845_EBI: usize = 0;
const SDM845_MX: usize = 1;
const SDM845_MX_AO: usize = 2;
const SDM845_CX: usize = 3;
const SDM845_CX_AO: usize = 4;
const SDM845_LMX: usize = 5;
const SDM845_LCX: usize = 6;
const SDM845_GFX: usize = 7;
const SDM845_MSS: usize = 8;

/// A domain's description, the static part of Linux's `struct rpmhpd`.
pub struct RpmhpdDesc {
    name: &'static str,
    res_name: &'static str,
    /// Its active-only peer, or the domain it is the peer of.
    peer: Option<usize>,
    /// The domain it is a subdomain of.
    parent: Option<usize>,
    active_only: bool,
}

/// The changing part of Linux's `struct rpmhpd`.
#[derive(Clone, Copy)]
struct RpmhpdState {
    addr: u32,
    corner: u32,
    active_corner: u32,
    enable_corner: u32,
    level: [u32; RPMH_ARC_MAX_LEVELS],
    level_count: u32,
    enabled: bool,
    state_synced: bool,
}

impl Default for RpmhpdState {
    fn default() -> RpmhpdState {
        RpmhpdState {
            addr: 0,
            corner: 0,
            active_corner: 0,
            enable_corner: 0,
            level: [0; RPMH_ARC_MAX_LEVELS],
            level_count: 0,
            enabled: false,
            state_synced: false,
        }
    }
}

const fn pd(name: &'static str, res_name: &'static str) -> RpmhpdDesc {
    RpmhpdDesc {
        name,
        res_name,
        peer: None,
        parent: None,
        active_only: false,
    }
}

/// `sdm845_rpmhpds`: CX and its active-only peer sit inside MX and its
/// peer (`cx_w_mx_parent`).
static SDM845_RPMHPDS: [Option<RpmhpdDesc>; 9] = {
    let mut pds = [const { None }; 9];
    pds[SDM845_CX] = Some(RpmhpdDesc {
        peer: Some(SDM845_CX_AO),
        parent: Some(SDM845_MX),
        ..pd("cx", "cx.lvl")
    });
    pds[SDM845_CX_AO] = Some(RpmhpdDesc {
        peer: Some(SDM845_CX),
        parent: Some(SDM845_MX_AO),
        active_only: true,
        ..pd("cx_ao", "cx.lvl")
    });
    pds[SDM845_EBI] = Some(pd("ebi", "ebi.lvl"));
    pds[SDM845_GFX] = Some(pd("gfx", "gfx.lvl"));
    pds[SDM845_LCX] = Some(pd("lcx", "lcx.lvl"));
    pds[SDM845_LMX] = Some(pd("lmx", "lmx.lvl"));
    pds[SDM845_MSS] = Some(pd("mss", "mss.lvl"));
    pds[SDM845_MX] = Some(RpmhpdDesc {
        peer: Some(SDM845_MX_AO),
        ..pd("mx", "mx.lvl")
    });
    pds[SDM845_MX_AO] = Some(RpmhpdDesc {
        peer: Some(SDM845_MX),
        active_only: true,
        ..pd("mx_ao", "mx.lvl")
    });
    pds
};

/// Every domain of the provider, under Linux's `rpmhpd_lock`: a
/// domain's votes depend on its peer's.
struct Shared {
    dev: Device,
    descs: &'static [Option<RpmhpdDesc>],
    states: Mutex<Vec<RpmhpdState>>,
}

/// One domain, as the power domain framework sees it.
struct Rpmhpd {
    shared: Arc<Shared>,
    index: usize,
}

fn to_active_sleep(desc: &RpmhpdDesc, corner: u32) -> (u32, u32) {
    let active = corner;
    let sleep = if desc.active_only { 0 } else { active };
    (active, sleep)
}

impl Rpmhpd {
    fn desc(&self) -> &'static RpmhpdDesc {
        self.shared.descs[self.index]
            .as_ref()
            .expect("only described domains are registered")
    }

    fn send_corner(&self, addr: u32, state: RpmhState, corner: u32, sync: bool) -> Result {
        let cmd = [TcsCmd {
            addr,
            data: corner,
            wait: false,
        }];
        // Wait for an ack only when we are increasing the perf state of
        // the power domain.
        if sync {
            rpmh::rpmh_write(&self.shared.dev, state, &cmd)
        } else {
            rpmh::rpmh_write_async(&self.shared.dev, state, &cmd)
        }
    }

    fn aggregate_corner(&self, states: &mut [RpmhpdState], corner: u32) -> Result {
        let desc = self.desc();
        let pd = states[self.index];

        let (this_active_corner, this_sleep_corner) = if pd.state_synced {
            to_active_sleep(desc, corner)
        } else {
            // Clamp to highest corner if sync_state hasn't happened.
            (pd.level_count - 1, pd.level_count - 1)
        };

        let (peer_active_corner, peer_sleep_corner) = match desc.peer {
            Some(peer) if states[peer].enabled => {
                let peer_desc = self.shared.descs[peer]
                    .as_ref()
                    .expect("peers are described");
                let peer_enabled_corner = states[peer].corner.max(states[peer].enable_corner);
                to_active_sleep(peer_desc, peer_enabled_corner)
            }
            _ => (0, 0),
        };

        let active_corner = this_active_corner.max(peer_active_corner);
        self.send_corner(
            pd.addr,
            RpmhState::ActiveOnly,
            active_corner,
            active_corner > pd.active_corner,
        )?;
        states[self.index].active_corner = active_corner;

        if let Some(peer) = desc.peer {
            states[peer].active_corner = active_corner;
            self.send_corner(pd.addr, RpmhState::WakeOnly, active_corner, false)?;
            let sleep_corner = this_sleep_corner.max(peer_sleep_corner);
            return self.send_corner(pd.addr, RpmhState::Sleep, sleep_corner, false);
        }
        Ok(())
    }
}

impl PowerDomainOps for Rpmhpd {
    fn power_on(&self) -> Result {
        let mut states = self.shared.states.lock();
        let pd = states[self.index];
        let corner = pd.corner.max(pd.enable_corner);
        self.aggregate_corner(&mut states, corner)?;
        states[self.index].enabled = true;
        Ok(())
    }

    fn power_off(&self) -> Result {
        let mut states = self.shared.states.lock();
        self.aggregate_corner(&mut states, 0)?;
        states[self.index].enabled = false;
        Ok(())
    }

    fn set_performance_state(&self, level: u32) -> Result {
        let mut states = self.shared.states.lock();
        let pd = states[self.index];
        let count = pd.level_count as usize;
        let mut i = (0..count).find(|&i| level <= pd.level[i]).unwrap_or(count) as u32;

        // If the level requested is more than that supported by the max
        // corner, just set it to max anyway.
        if i as usize == count {
            i = i.saturating_sub(1);
        }

        if pd.enabled {
            // Ensure that the domain isn't turn off.
            i = i.max(pd.enable_corner);
            self.aggregate_corner(&mut states, i)?;
        }

        states[self.index].corner = i;
        Ok(())
    }
}

/// `rpmhpd_sync_state`: the domains' consumers all have drivers, so each
/// domain may drop from its highest level to what they vote for.
fn rpmhpd_sync_state(shared: &Arc<Shared>, node: &kernel::device::property::FwNode) {
    pm_domain::of_genpd_sync_state(node);

    let mut states = shared.states.lock();
    for (index, desc) in shared.descs.iter().enumerate() {
        let Some(desc) = desc else { continue };
        states[index].state_synced = true;
        let pd = states[index];
        let corner = if pd.enabled {
            pd.corner.max(pd.enable_corner)
        } else {
            0
        };
        let domain = Rpmhpd {
            shared: shared.clone(),
            index,
        };
        if domain.aggregate_corner(&mut states, corner).is_err() {
            dev_err!(&shared.dev, "failed to sync {}\n", desc.res_name);
        }
    }
}

/// Read a domain's levels from Command DB.
fn update_level_mapping(desc: &RpmhpdDesc, pd: &mut RpmhpdState) -> Result {
    let buf = cmd_db::cmd_db_read_aux_data(desc.res_name)?;

    // 2 bytes used for each command DB aux data entry.
    let count = buf.len() / 2;
    if count > RPMH_ARC_MAX_LEVELS {
        return Err(EINVAL);
    }
    pd.level_count = count as u32;

    for i in 0..count {
        let level = u32::from(u16::from_le_bytes([buf[2 * i], buf[2 * i + 1]]));
        // Most HW won't function properly at Retention. The minimum
        // operational level is the first level above Retention. The small
        // subset of HW that can operate at Retention isn't controlled by
        // HLOS. Skip the Retention level to avoid HW failures when the PD
        // is enabled without first having an explicit OPP level set.
        if level == RPMH_REGULATOR_LEVEL_RETENTION {
            continue;
        }

        pd.level[i] = level;

        // Remember the first corner with non-zero level.
        if pd.level[pd.enable_corner as usize] == 0 && pd.level[i] != 0 {
            pd.enable_corner = i as u32;
        }

        // The AUX data may be zero padded. These 0 valued entries at the
        // end of the map must be ignored.
        if i > 0 && pd.level[i] == 0 {
            pd.level_count = i as u32;
            break;
        }
    }
    if pd.level_count == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// What the driver keeps while bound.
struct RpmhpdData {
    node: kernel::device::property::FwNode,
}

impl Drop for RpmhpdData {
    fn drop(&mut self) {
        pm_domain::del_provider(&self.node);
    }
}

struct RpmhpdDriver;

kernel::of_device_table!(
    RPMHPD_MATCH_TABLE,
    &'static [Option<RpmhpdDesc>],
    [(
        of::DeviceId::new(c"qcom,sdm845-rpmhpd"),
        &SDM845_RPMHPDS as &[Option<RpmhpdDesc>]
    )]
);

impl platform::Driver for RpmhpdDriver {
    type IdInfo = &'static [Option<RpmhpdDesc>];
    type Data<'bound> = RpmhpdData;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&RPMHPD_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<RpmhpdData, Error> + 'bound {
        let dev = pdev.as_ref();
        let descs: &'static [Option<RpmhpdDesc>] = id_info.ok_or(EINVAL)?;
        let node = dev.fwnode().ok_or(EINVAL)?.clone();
        cmd_db::cmd_db_ready()?;

        let mut states = Vec::new();
        states.resize(descs.len(), RpmhpdState::default());
        for (i, desc) in descs.iter().enumerate() {
            let Some(desc) = desc else { continue };
            states[i].addr = cmd_db::cmd_db_read_addr(desc.res_name);
            if states[i].addr == 0 {
                dev_err!(
                    dev,
                    "Could not find RPMh address for resource {}\n",
                    desc.res_name
                );
                return Err(ENODEV);
            }

            if cmd_db::cmd_db_read_slave_id(desc.res_name) != cmd_db::CmdDbHwType::Arc {
                dev_err!(dev, "RPMh slave ID mismatch\n");
                return Err(EINVAL);
            }

            update_level_mapping(desc, &mut states[i])?;
        }

        let shared = Arc::new(Shared {
            dev: (**dev).clone(),
            descs,
            states: kernel::sync::Mutex::__new(states),
        });

        let mut domains: Vec<Option<GenericPmDomain>> = Vec::new();
        for (index, desc) in descs.iter().enumerate() {
            let domain = match desc {
                Some(desc) => Some(GenericPmDomain::new(
                    desc.name,
                    Arc::new(Rpmhpd {
                        shared: shared.clone(),
                        index,
                    }),
                    true,
                )?),
                None => None,
            };
            domains.push(domain);
        }

        // Add subdomains.
        for (index, desc) in descs.iter().enumerate() {
            if let (Some(desc), Some(domain)) = (desc, &domains[index])
                && let Some(parent) = desc.parent.and_then(|parent| domains[parent].as_ref())
            {
                parent.add_subdomain(domain)?;
            }
        }

        pm_domain::add_provider_onecell(&node, domains);
        // The driver's own sync_state, which Linux gives the driver
        // (`.sync_state`) and so takes the place of genpd's.
        kernel::driver::sync_state::clear(&node);
        let synced = node.clone();
        let _ = kernel::driver::sync_state::set(
            &node,
            Arc::new(move || rpmhpd_sync_state(&shared, &synced)),
        );
        Ok(RpmhpdData { node })
    }
}

kernel::module_platform_driver! {
    type: RpmhpdDriver,
    name: "qcom-rpmhpd",
    authors: ["The Linux Foundation"],
    description: "Qualcomm Technologies, Inc. RPMh Power Domain Driver",
    license: "GPL v2",
}
