// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/soc/qcom/rpmh.c and
// include/soc/qcom/rpmh.h (GPL-2.0), onto kestrel-rfl.

//! RPMh client API: what the drivers of RPMh's resources (clocks,
//! regulators, power domains, interconnects) call to vote.
//!
//! A client is a child of the RSC's device tree node; its votes go to its
//! parent's controller. Active votes are sent at once; sleep and wake
//! votes are cached and written to the sleep and wake TCSes by
//! [`rpmh_flush`].

use core::sync::atomic::AtomicU32;

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Device;
use kernel::prelude::*;
use kernel::sync::Completion;
use kernel::time::Delta;

use crate::rpmh_rsc::{
    MAX_RPMH_PAYLOAD, RpmhRequest, RpmhState, RscDrv, TcsCmd, TcsRequest, controller,
};

const RPMH_TIMEOUT_MS: i64 = 10_000;

/// The controller of a client: its parent node's.
fn get_rpmh_ctrlr(dev: &Device) -> Result<Arc<RscDrv>> {
    let parent = dev.fwnode().and_then(|node| node.parent()).ok_or(ENODEV)?;
    controller(parent.path())
}

/// Called by the controller when a request is done.
pub(crate) fn rpmh_tx_done(req: &RpmhRequest) {
    // Signal the blocking thread we are done.
    if let Some(completion) = &req.completion {
        completion.complete();
    }
}

/// Cache a vote for the sleep and wake sets.
fn cache_rpm_request(drv: &RscDrv, state: RpmhState, cmd: &TcsCmd) {
    let mut ctrlr = drv.client.lock();
    let index = match ctrlr.cache.iter().position(|req| req.addr == cmd.addr) {
        Some(index) => index,
        None => {
            ctrlr.cache.push(crate::rpmh_rsc::CacheReq {
                addr: cmd.addr,
                sleep_val: u32::MAX,
                wake_val: u32::MAX,
            });
            ctrlr.cache.len() - 1
        }
    };
    let req = &mut ctrlr.cache[index];
    let (old_sleep_val, old_wake_val) = (req.sleep_val, req.wake_val);

    match state {
        RpmhState::ActiveOnly | RpmhState::WakeOnly => req.wake_val = cmd.data,
        RpmhState::Sleep => req.sleep_val = cmd.data,
    }

    let changed = (req.sleep_val != old_sleep_val || req.wake_val != old_wake_val)
        && req.sleep_val != u32::MAX
        && req.wake_val != u32::MAX;
    ctrlr.dirty |= changed;
}

fn rpmh_write_inner(drv: &RscDrv, state: RpmhState, rpm_msg: &Arc<RpmhRequest>) -> Result {
    if !rpm_msg.msg.is_read {
        // Cache the request in our store and link the payload.
        for cmd in &rpm_msg.msg.cmds {
            cache_rpm_request(drv, state, cmd);
        }
    }

    if state == RpmhState::ActiveOnly {
        drv.rpmh_rsc_send_data(rpm_msg)
    } else {
        // Clean up our call by spoofing tx_done.
        rpmh_tx_done(rpm_msg);
        Ok(())
    }
}

fn fill_rpmh_msg(
    state: RpmhState,
    cmd: &[TcsCmd],
    is_read: bool,
    wait: bool,
) -> Result<Arc<RpmhRequest>> {
    if cmd.is_empty() || cmd.len() > MAX_RPMH_PAYLOAD {
        return Err(EINVAL);
    }

    Ok(Arc::new(RpmhRequest {
        msg: TcsRequest {
            state,
            is_read,
            wait_for_compl: wait,
            cmds: cmd.to_vec(),
        },
        completion: wait.then(Completion::new_value),
        response: AtomicU32::new(0),
    }))
}

fn wait(rpm_msg: &RpmhRequest) -> Result {
    let done = rpm_msg.completion.as_ref().is_none_or(|completion| {
        completion.wait_for_completion_timeout(Delta::from_millis(RPMH_TIMEOUT_MS))
    });
    if done { Ok(()) } else { Err(ETIMEDOUT) }
}

/// Read a resource value: `cmd.addr` in, `cmd.data` out.
pub fn rpmh_read(dev: &Device, cmd: &mut TcsCmd) -> Result {
    let drv = get_rpmh_ctrlr(dev)?;
    let rpm_msg = fill_rpmh_msg(
        RpmhState::ActiveOnly,
        core::slice::from_ref(cmd),
        true,
        true,
    )?;
    rpmh_write_inner(&drv, RpmhState::ActiveOnly, &rpm_msg)?;
    let result = wait(&rpm_msg);
    cmd.data = rpm_msg.response.load(core::sync::atomic::Ordering::Acquire);
    result
}

/// Write a set of RPMH commands without waiting for them.
pub fn rpmh_write_async(dev: &Device, state: RpmhState, cmd: &[TcsCmd]) -> Result {
    let drv = get_rpmh_ctrlr(dev)?;
    let rpm_msg = fill_rpmh_msg(state, cmd, false, false)?;
    rpmh_write_inner(&drv, state, &rpm_msg)
}

/// Write a set of RPMH commands and block until the response.
pub fn rpmh_write(dev: &Device, state: RpmhState, cmd: &[TcsCmd]) -> Result {
    let drv = get_rpmh_ctrlr(dev)?;
    let rpm_msg = fill_rpmh_msg(state, cmd, false, true)?;
    rpmh_write_inner(&drv, state, &rpm_msg)?;
    let result = wait(&rpm_msg);
    if result.is_err() {
        pr_warn!("RPMh write timed out, addr {:#x}\n", cmd[0].addr);
    }
    result
}

/// Write multiple sets of RPMH commands and wait for the batch to
/// finish: `n` gives how many commands of `cmd` each set has.
pub fn rpmh_write_batch(dev: &Device, state: RpmhState, cmd: &[TcsCmd], n: &[u32]) -> Result {
    let drv = get_rpmh_ctrlr(dev)?;
    let count = n.iter().take_while(|&&n| n > 0).count();
    if count == 0 {
        return Err(EINVAL);
    }

    let mut rpm_msgs = Vec::with_capacity(count);
    let mut at = 0;
    for &len in &n[..count] {
        let end = at + len as usize;
        rpm_msgs.push(fill_rpmh_msg(
            state,
            cmd.get(at..end).ok_or(EINVAL)?,
            false,
            true,
        )?);
        at = end;
    }

    if state != RpmhState::ActiveOnly {
        let mut ctrlr = drv.client.lock();
        ctrlr
            .batch_cache
            .push(rpm_msgs.iter().map(|msg| msg.msg.clone()).collect());
        ctrlr.dirty = true;
        return Ok(());
    }

    let mut sent = 0;
    let mut result = Ok(());
    for rpm_msg in &rpm_msgs {
        if let Err(error) = drv.rpmh_rsc_send_data(rpm_msg) {
            pr_err!(
                "Error({:?}) sending RPMH message addr={:#x}\n",
                error,
                rpm_msg.msg.cmds[0].addr
            );
            result = Err(error);
            break;
        }
        sent += 1;
    }

    for rpm_msg in rpm_msgs[..sent].iter().rev() {
        if wait(rpm_msg).is_err() {
            // Better hope they never finish because they'll signal the
            // completion that we're going to free once we've returned
            // from this function.
            pr_warn!("RPMh batch timed out\n");
            return Err(ETIMEDOUT);
        }
    }
    result
}

fn send_single(drv: &RscDrv, state: RpmhState, addr: u32, data: u32) -> Result {
    // Wake sets are always complete and sleep sets are not.
    let msg = TcsRequest {
        state,
        is_read: false,
        wait_for_compl: state == RpmhState::WakeOnly,
        cmds: Vec::from([TcsCmd {
            addr,
            data,
            wait: false,
        }]),
    };
    drv.rpmh_rsc_write_ctrl_data(&msg)
}

/// Flushes the buffered sleep and wake sets to TCSes, Linux's
/// `rpmh_flush`: what Linux does as the last CPU goes down.
pub fn rpmh_flush(drv: &RscDrv) -> Result {
    /// A cached vote: address, sleep value, wake value.
    type Vote = (u32, u32, u32);
    let (dirty, batches, votes): (bool, Vec<Vec<TcsRequest>>, Vec<Vote>) = {
        let ctrlr = drv.client.lock();
        (
            ctrlr.dirty,
            ctrlr.batch_cache.clone(),
            ctrlr
                .cache
                .iter()
                .map(|req| (req.addr, req.sleep_val, req.wake_val))
                .collect(),
        )
    };
    if !dirty {
        return Ok(());
    }

    // Invalidate the TCSes first to avoid stale data.
    drv.rpmh_rsc_invalidate()?;

    // First flush the cached batch requests.
    for batch in &batches {
        for msg in batch {
            drv.rpmh_rsc_write_ctrl_data(msg)?;
        }
    }

    for (addr, sleep_val, wake_val) in votes {
        // A vote is only flushed if it has both a sleep and a wake value
        // and they differ.
        if sleep_val == u32::MAX || wake_val == u32::MAX || sleep_val == wake_val {
            continue;
        }
        send_single(drv, RpmhState::Sleep, addr, sleep_val)?;
        send_single(drv, RpmhState::WakeOnly, addr, wake_val)?;
    }

    drv.client.lock().dirty = false;
    Ok(())
}

/// Invalidate sleep and wake sets in batch_cache.
pub fn rpmh_invalidate(dev: &Device) -> Result {
    let drv = get_rpmh_ctrlr(dev)?;
    let mut ctrlr = drv.client.lock();
    ctrlr.batch_cache.clear();
    ctrlr.dirty = true;
    Ok(())
}
