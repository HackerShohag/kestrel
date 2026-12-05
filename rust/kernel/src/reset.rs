// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Reset controllers: lines that hold a block of the chip in reset.
//!
//! Linux's Rust crate has no reset API yet; this one is Kestrel's, shaped
//! like Linux's C one: a controller implements [`ResetOps`] (Linux's
//! `reset_control_ops`) and registers for its device tree node
//! ([`add_controller`], `reset_controller_register`); a consumer gets a
//! line by its node's `resets` and `reset-names` ([`ResetControl::get`],
//! `reset_control_get_exclusive`) and asserts and deasserts it. A line
//! whose controller has not come makes the consumer wait
//! (`EPROBE_DEFER`). Controllers here take one argument per line, the
//! line's number, as Linux's default `of_reset_simple_xlate`.

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::{FwNode, NArgs};
use crate::error::{EINVAL, ENOENT, ENOTSUPP, EPROBE_DEFER, Result};
use crate::str::CStr;

/// What a reset controller does, Linux's `struct reset_control_ops`.
pub trait ResetOps: Send + Sync + 'static {
    /// Put line `id` in reset.
    fn assert(&self, id: u64) -> Result;
    /// Take line `id` out of reset.
    fn deassert(&self, id: u64) -> Result;
    /// Pulse line `id`: in reset and out again.
    fn reset(&self, id: u64) -> Result {
        self.assert(id)?;
        self.deassert(id)
    }
    /// Whether line `id` is in reset.
    fn status(&self, id: u64) -> Result<bool> {
        let _ = id;
        Err(ENOTSUPP)
    }
}

struct Controller {
    path: Arc<str>,
    ops: Arc<dyn ResetOps>,
    nr_resets: u64,
}

static CONTROLLERS: kestrel_core::sync::SpinLock<Vec<Controller>> =
    kestrel_core::sync::SpinLock::new(Vec::new());

/// Offer `nr_resets` lines for `node`, Linux's
/// `reset_controller_register`.
pub fn add_controller(node: &FwNode, ops: Arc<dyn ResetOps>, nr_resets: u64) {
    let mut controllers = CONTROLLERS.lock();
    controllers.retain(|controller| &*controller.path != node.path());
    controllers.push(Controller {
        path: Arc::from(node.path()),
        ops,
        nr_resets,
    });
}

/// Stop offering the lines of `node`.
pub fn del_controller(node: &FwNode) {
    CONTROLLERS
        .lock()
        .retain(|controller| &*controller.path != node.path());
}

/// A reset line a consumer holds, Linux's `struct reset_control`.
pub struct ResetControl {
    ops: Arc<dyn ResetOps>,
    id: u64,
}

impl ResetControl {
    /// The line of `dev` called `name` in `reset-names` (or its first
    /// line). `EPROBE_DEFER` while its controller has not come.
    pub fn get(dev: &Device, name: Option<&CStr>) -> Result<ResetControl> {
        let node = dev.fwnode().ok_or(ENOENT)?;
        ResetControl::of_get(node, name)
    }

    /// The line of `node` called `name` (or its first line).
    pub fn of_get(node: &FwNode, name: Option<&CStr>) -> Result<ResetControl> {
        let index = match name {
            Some(name) => node
                .property_match_string(c"reset-names", name)
                .map_err(|_| ENOENT)?,
            None => 0,
        };
        let reference = node.property_get_reference_args(
            c"resets",
            NArgs::Prop(c"#reset-cells"),
            index as u32,
        )?;
        let id = *reference.as_slice().first().ok_or(EINVAL)?;
        let controllers = CONTROLLERS.lock();
        let controller = controllers
            .iter()
            .find(|controller| *controller.path == *reference.fwnode().path())
            .ok_or(EPROBE_DEFER)?;
        if id >= controller.nr_resets {
            return Err(EINVAL);
        }
        Ok(ResetControl {
            ops: controller.ops.clone(),
            id,
        })
    }

    /// The line, if the device has one called `name`.
    pub fn get_optional(dev: &Device, name: Option<&CStr>) -> Result<Option<ResetControl>> {
        match ResetControl::get(dev, name) {
            Ok(control) => Ok(Some(control)),
            Err(error) if error == ENOENT => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Put the line in reset.
    pub fn assert(&self) -> Result {
        self.ops.assert(self.id)
    }

    /// Take the line out of reset.
    pub fn deassert(&self) -> Result {
        self.ops.deassert(self.id)
    }

    /// Pulse the line.
    pub fn reset(&self) -> Result {
        self.ops.reset(self.id)
    }

    /// Whether the line is in reset.
    pub fn status(&self) -> Result<bool> {
        self.ops.status(self.id)
    }

    /// The line's number at its controller.
    pub fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SpinLock;

    struct Lines(SpinLock<Vec<u64>>);

    impl ResetOps for Lines {
        fn assert(&self, id: u64) -> Result {
            self.0.lock().push(id);
            Ok(())
        }
        fn deassert(&self, id: u64) -> Result {
            self.0.lock().retain(|line| *line != id);
            Ok(())
        }
        fn status(&self, id: u64) -> Result<bool> {
            Ok(self.0.lock().contains(&id))
        }
    }

    #[test]
    fn consumers_find_their_lines() {
        let mut tree = crate::testing::FdtBuilder::new();
        tree.begin("");
        tree.begin("gcc");
        tree.cells("#reset-cells", &[1]);
        tree.cells("phandle", &[4]);
        tree.end();
        tree.begin("ufs");
        tree.cells("resets", &[4, 7]);
        tree.strings("reset-names", &["rst"]);
        tree.end();
        tree.end();
        let root = FwNode::root(tree.finish()).unwrap();
        let gcc = (*root.get_child_by_name(c"gcc").unwrap()).clone();
        let ufs = (*root.get_child_by_name(c"ufs").unwrap()).clone();
        assert_eq!(
            ResetControl::of_get(&ufs, Some(c"rst")).err(),
            Some(EPROBE_DEFER)
        );

        let lines = Arc::new(Lines(SpinLock::__new(Vec::new())));
        add_controller(&gcc, lines.clone(), 8);
        let rst = ResetControl::of_get(&ufs, Some(c"rst")).unwrap();
        assert_eq!(rst.id(), 7);
        rst.assert().unwrap();
        assert_eq!(rst.status(), Ok(true));
        rst.deassert().unwrap();
        assert_eq!(rst.status(), Ok(false));
        assert_eq!(
            ResetControl::of_get(&ufs, Some(c"other")).err(),
            Some(ENOENT)
        );
        add_controller(&gcc, lines, 4);
        assert_eq!(
            ResetControl::of_get(&ufs, None).err(),
            Some(EINVAL),
            "line 7 of 4"
        );
    }
}
