// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What drivers import with `use kernel::prelude::*`, as in Linux.

pub use core::pin::Pin;

pub use core::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

pub use macros::{fmt, pin_data, pinned_drop, vtable};

pub use crate::alloc::{Box, KBox, KVBox, KVVec, KVec, VBox, VVec, flags::*};
pub use crate::error::{Error, Result, code::*};
pub use crate::init::{InPlaceInit, Init, PinInit, PinnedDrop, Zeroable};
pub use crate::str::{CStr, CStrExt as _, CString};
pub use crate::{
    InPlaceModule, Module, ThisModule, build_assert, build_error, init, kvec, module, pin_init,
    try_init, try_pin_init,
};
pub use crate::{dev_alert, dev_crit, dev_dbg, dev_emerg, dev_err, dev_info, dev_notice, dev_warn};
pub use crate::{
    pr_alert, pr_cont, pr_crit, pr_debug, pr_emerg, pr_err, pr_info, pr_notice, pr_warn,
};
