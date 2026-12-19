// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018, 2020, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/gcc-sdm845.c (GPL-2.0),
// onto kestrel-rfl. The tables were converted from the C ones by a script
// and checked against them; their order and names are Linux's.

//! The SDM845's global clock controller (GCC): the PLLs, root clock
//! generators and branches that clock the chip's peripherals (USB, UFS,
//! the serial engines, PCIe), its power switches (GDSCs) and its block
//! resets.
//!
//! Only the SDM845's tables are translated. The SDM670's and the two
//! LPASS clocks that Linux builds only with `CONFIG_SDM_LPASSCC_845` are
//! left out.

#![allow(clippy::unreadable_literal)]

use kernel::clk::provider::flags::{CLK_IS_CRITICAL, CLK_SET_RATE_PARENT};
use kernel::device::Core;
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::{of, platform, pm_domain};

use crate::clk_alpha_pll::{AlphaPllDesc, AlphaPllPostdivDesc};
use crate::clk_branch::{
    BRANCH_HALT, BRANCH_HALT_DELAY, BRANCH_HALT_SKIP, BRANCH_HALT_VOTED, BRANCH_VOTED, BranchDesc,
    BranchOps,
};
use crate::clk_rcg2::{Rcg2Desc, Rcg2Ops};
use crate::common::{
    ClkRegmapDesc, FreqTbl, InitDesc, ParentDesc, ParentMap, QcomCc, QcomCcDesc, QcomClk, f,
    qcom_cc_really_probe,
};
use crate::gdsc::{GdscDesc, POLL_CFG_GDSCR, PWRSTS_OFF_ON, VOTABLE};
use crate::reset::QcomResetMap;

// The sources of the RCGs' parent maps.
const P_BI_TCXO: u8 = 0;
const P_AUD_REF_CLK: u8 = 1;
const P_GPLL0_OUT_EVEN: u8 = 2;
const P_GPLL0_OUT_MAIN: u8 = 3;
const P_GPLL4_OUT_MAIN: u8 = 4;
const P_SLEEP_CLK: u8 = 6;

static GCC_PARENT_MAP_0: [ParentMap; 3] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_GPLL0_OUT_MAIN,
        cfg: 1,
    },
    ParentMap {
        src: P_GPLL0_OUT_EVEN,
        cfg: 6,
    },
];
static GCC_PARENT_MAP_1: [ParentMap; 4] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_GPLL0_OUT_MAIN,
        cfg: 1,
    },
    ParentMap {
        src: P_SLEEP_CLK,
        cfg: 5,
    },
    ParentMap {
        src: P_GPLL0_OUT_EVEN,
        cfg: 6,
    },
];
static GCC_PARENT_MAP_2: [ParentMap; 2] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_SLEEP_CLK,
        cfg: 5,
    },
];
static GCC_PARENT_MAP_3: [ParentMap; 2] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_GPLL0_OUT_MAIN,
        cfg: 1,
    },
];
static GCC_PARENT_MAP_4: [ParentMap; 1] = [ParentMap {
    src: P_BI_TCXO,
    cfg: 0,
}];
static GCC_PARENT_MAP_6: [ParentMap; 4] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_GPLL0_OUT_MAIN,
        cfg: 1,
    },
    ParentMap {
        src: P_AUD_REF_CLK,
        cfg: 2,
    },
    ParentMap {
        src: P_GPLL0_OUT_EVEN,
        cfg: 6,
    },
];
static GCC_PARENT_MAP_10: [ParentMap; 4] = [
    ParentMap {
        src: P_BI_TCXO,
        cfg: 0,
    },
    ParentMap {
        src: P_GPLL0_OUT_MAIN,
        cfg: 1,
    },
    ParentMap {
        src: P_GPLL4_OUT_MAIN,
        cfg: 5,
    },
    ParentMap {
        src: P_GPLL0_OUT_EVEN,
        cfg: 6,
    },
];

static GCC_PARENT_DATA_0: [ParentDesc; 3] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Hw("gpll0_out_even"),
];
static GCC_PARENT_DATA_1: [ParentDesc; 4] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Fw {
        fw_name: "sleep_clk",
        name: "core_pi_sleep_clk",
    },
    ParentDesc::Hw("gpll0_out_even"),
];
static GCC_PARENT_DATA_2: [ParentDesc; 2] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Fw {
        fw_name: "sleep_clk",
        name: "core_pi_sleep_clk",
    },
];
static GCC_PARENT_DATA_3: [ParentDesc; 2] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
];
static GCC_PARENT_DATA_4: [ParentDesc; 1] = [ParentDesc::Fw {
    fw_name: "bi_tcxo",
    name: "bi_tcxo",
}];
static GCC_PARENT_DATA_6: [ParentDesc; 4] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Fw {
        fw_name: "aud_ref_clk",
        name: "aud_ref_clk",
    },
    ParentDesc::Hw("gpll0_out_even"),
];
static GCC_PARENT_DATA_7_AO: [ParentDesc; 4] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo_ao",
        name: "bi_tcxo_ao",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Hw("gpll0_out_even"),
    ParentDesc::Fw {
        fw_name: "core_bi_pll_test_se",
        name: "core_bi_pll_test_se",
    },
];
static GCC_PARENT_DATA_8: [ParentDesc; 3] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Fw {
        fw_name: "core_bi_pll_test_se",
        name: "core_bi_pll_test_se",
    },
];
static GCC_PARENT_DATA_8_AO: [ParentDesc; 3] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo_ao",
        name: "bi_tcxo_ao",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Fw {
        fw_name: "core_bi_pll_test_se",
        name: "core_bi_pll_test_se",
    },
];
static GCC_PARENT_DATA_10: [ParentDesc; 4] = [
    ParentDesc::Fw {
        fw_name: "bi_tcxo",
        name: "bi_tcxo",
    },
    ParentDesc::Hw("gpll0"),
    ParentDesc::Hw("gpll4"),
    ParentDesc::Hw("gpll0_out_even"),
];

static FTBL_GCC_CPUSS_AHB_CLK_SRC: [FreqTbl; 1] = [f(19200000, P_BI_TCXO, 2, 0, 0)];
static FTBL_GCC_CPUSS_RBCPR_CLK_SRC: [FreqTbl; 1] = [f(19200000, P_BI_TCXO, 2, 0, 0)];
static FTBL_GCC_GP1_CLK_SRC: [FreqTbl; 0] = [];
static FTBL_GCC_PCIE_0_AUX_CLK_SRC: [FreqTbl; 2] = [
    f(9600000, P_BI_TCXO, 4, 0, 0),
    f(19200000, P_BI_TCXO, 2, 0, 0),
];
static FTBL_GCC_PCIE_PHY_REFGEN_CLK_SRC: [FreqTbl; 2] = [
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
];
static FTBL_GCC_QSPI_CORE_CLK_SRC: [FreqTbl; 4] = [
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
    f(150000000, P_GPLL0_OUT_MAIN, 8, 0, 0),
    f(300000000, P_GPLL0_OUT_MAIN, 4, 0, 0),
];
static FTBL_GCC_PDM2_CLK_SRC: [FreqTbl; 3] = [
    f(9600000, P_BI_TCXO, 4, 0, 0),
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(60000000, P_GPLL0_OUT_MAIN, 20, 0, 0),
];
static FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC: [FreqTbl; 15] = [
    f(7372800, P_GPLL0_OUT_EVEN, 2, 384, 15625),
    f(14745600, P_GPLL0_OUT_EVEN, 2, 768, 15625),
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(29491200, P_GPLL0_OUT_EVEN, 2, 1536, 15625),
    f(32000000, P_GPLL0_OUT_EVEN, 2, 8, 75),
    f(48000000, P_GPLL0_OUT_EVEN, 2, 4, 25),
    f(64000000, P_GPLL0_OUT_EVEN, 2, 16, 75),
    f(80000000, P_GPLL0_OUT_EVEN, 2, 4, 15),
    f(96000000, P_GPLL0_OUT_EVEN, 2, 8, 25),
    f(100000000, P_GPLL0_OUT_EVEN, 6, 0, 0),
    f(102400000, P_GPLL0_OUT_EVEN, 2, 128, 375),
    f(112000000, P_GPLL0_OUT_EVEN, 2, 28, 75),
    f(117964800, P_GPLL0_OUT_EVEN, 2, 6144, 15625),
    f(120000000, P_GPLL0_OUT_EVEN, 5, 0, 0),
    f(128000000, P_GPLL0_OUT_MAIN, 2, 16, 75),
];
static FTBL_GCC_SDCC2_APPS_CLK_SRC: [FreqTbl; 7] = [
    f(400000, P_BI_TCXO, 24, 1, 4),
    f(9600000, P_BI_TCXO, 4, 0, 0),
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(25000000, P_GPLL0_OUT_EVEN, 24, 0, 0),
    f(50000000, P_GPLL0_OUT_EVEN, 12, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
    f(201500000, P_GPLL4_OUT_MAIN, 8, 0, 0),
];
static FTBL_GCC_SDCC4_APPS_CLK_SRC: [FreqTbl; 6] = [
    f(400000, P_BI_TCXO, 24, 1, 4),
    f(9600000, P_BI_TCXO, 4, 0, 0),
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(25000000, P_GPLL0_OUT_MAIN, 24, 1, 2),
    f(50000000, P_GPLL0_OUT_MAIN, 24, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
];
static FTBL_GCC_TSIF_REF_CLK_SRC: [FreqTbl; 1] = [f(105495, P_BI_TCXO, 4, 1, 91)];
static FTBL_GCC_UFS_CARD_AXI_CLK_SRC: [FreqTbl; 5] = [
    f(25000000, P_GPLL0_OUT_EVEN, 24, 0, 0),
    f(50000000, P_GPLL0_OUT_EVEN, 12, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
    f(200000000, P_GPLL0_OUT_MAIN, 6, 0, 0),
    f(240000000, P_GPLL0_OUT_MAIN, 5, 0, 0),
];
static FTBL_GCC_UFS_CARD_ICE_CORE_CLK_SRC: [FreqTbl; 4] = [
    f(37500000, P_GPLL0_OUT_EVEN, 16, 0, 0),
    f(75000000, P_GPLL0_OUT_EVEN, 8, 0, 0),
    f(150000000, P_GPLL0_OUT_MAIN, 8, 0, 0),
    f(300000000, P_GPLL0_OUT_MAIN, 4, 0, 0),
];
static FTBL_GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC: [FreqTbl; 3] = [
    f(37500000, P_GPLL0_OUT_EVEN, 16, 0, 0),
    f(75000000, P_GPLL0_OUT_MAIN, 16, 0, 0),
    f(150000000, P_GPLL0_OUT_MAIN, 8, 0, 0),
];
static FTBL_GCC_UFS_PHY_AXI_CLK_SRC: [FreqTbl; 5] = [
    f(25000000, P_GPLL0_OUT_EVEN, 24, 0, 0),
    f(50000000, P_GPLL0_OUT_EVEN, 12, 0, 0),
    f(100000000, P_GPLL0_OUT_MAIN, 12, 0, 0),
    f(200000000, P_GPLL0_OUT_MAIN, 6, 0, 0),
    f(240000000, P_GPLL0_OUT_MAIN, 5, 0, 0),
];
static FTBL_GCC_USB30_PRIM_MASTER_CLK_SRC: [FreqTbl; 5] = [
    f(33333333, P_GPLL0_OUT_EVEN, 18, 0, 0),
    f(66666667, P_GPLL0_OUT_EVEN, 9, 0, 0),
    f(133333333, P_GPLL0_OUT_MAIN, 9, 0, 0),
    f(200000000, P_GPLL0_OUT_MAIN, 6, 0, 0),
    f(240000000, P_GPLL0_OUT_MAIN, 5, 0, 0),
];
static FTBL_GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC: [FreqTbl; 4] = [
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(20000000, P_GPLL0_OUT_EVEN, 30, 0, 0),
    f(40000000, P_GPLL0_OUT_EVEN, 15, 0, 0),
    f(60000000, P_GPLL0_OUT_MAIN, 20, 0, 0),
];
static FTBL_GCC_VSENSOR_CLK_SRC: [FreqTbl; 3] = [
    f(19200000, P_BI_TCXO, 2, 0, 0),
    f(300000000, P_GPLL0_OUT_MAIN, 4, 0, 0),
    f(600000000, P_GPLL0_OUT_MAIN, 2, 0, 0),
];

static POST_DIV_TABLE_FABIA_EVEN: [(u32, u32); 4] = [(0x0, 1), (0x1, 2), (0x3, 4), (0x7, 8)];

static GPLL0: AlphaPllDesc = AlphaPllDesc {
    offset: 0x0,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gpll0",
        parents: &[ParentDesc::Fw {
            fw_name: "bi_tcxo",
            name: "bi_tcxo",
        }],
        flags: 0,
    },
};
static GPLL4: AlphaPllDesc = AlphaPllDesc {
    offset: 0x76000,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52000,
        enable_mask: 1 << 4,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gpll4",
        parents: &[ParentDesc::Fw {
            fw_name: "bi_tcxo",
            name: "bi_tcxo",
        }],
        flags: 0,
    },
};

static GPLL0_OUT_EVEN: AlphaPllPostdivDesc = AlphaPllPostdivDesc {
    offset: 0x0,
    post_div_shift: 8,
    post_div_table: &POST_DIV_TABLE_FABIA_EVEN,
    width: 4,
    init: InitDesc {
        name: "gpll0_out_even",
        parents: &[ParentDesc::Hw("gpll0")],
        flags: 0,
    },
};

static GCC_CPUSS_AHB_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x48014,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_CPUSS_AHB_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_cpuss_ahb_clk_src",
        parents: &GCC_PARENT_DATA_7_AO,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_CPUSS_RBCPR_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x4815c,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_3,
    freq_tbl: &FTBL_GCC_CPUSS_RBCPR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_cpuss_rbcpr_clk_src",
        parents: &GCC_PARENT_DATA_8_AO,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_GP1_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x64004,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_1,
    freq_tbl: &FTBL_GCC_GP1_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_gp1_clk_src",
        parents: &GCC_PARENT_DATA_1,
        flags: 0,
    },
    ops: Rcg2Ops::Gp,
};
static GCC_GP2_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x65004,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_1,
    freq_tbl: &FTBL_GCC_GP1_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_gp2_clk_src",
        parents: &GCC_PARENT_DATA_1,
        flags: 0,
    },
    ops: Rcg2Ops::Gp,
};
static GCC_GP3_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x66004,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_1,
    freq_tbl: &FTBL_GCC_GP1_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_gp3_clk_src",
        parents: &GCC_PARENT_DATA_1,
        flags: 0,
    },
    ops: Rcg2Ops::Gp,
};
static GCC_PCIE_0_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x6b028,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_2,
    freq_tbl: &FTBL_GCC_PCIE_0_AUX_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_pcie_0_aux_clk_src",
        parents: &GCC_PARENT_DATA_2,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_PCIE_1_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x8d028,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_2,
    freq_tbl: &FTBL_GCC_PCIE_0_AUX_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_pcie_1_aux_clk_src",
        parents: &GCC_PARENT_DATA_2,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_PCIE_PHY_REFGEN_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x6f014,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_PCIE_PHY_REFGEN_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_pcie_phy_refgen_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QSPI_CORE_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x4b008,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QSPI_CORE_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qspi_core_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Floor,
};
static GCC_PDM2_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x33010,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_PDM2_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_pdm2_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S0_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17034,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s0_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S1_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17164,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s1_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S2_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17294,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s2_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S3_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x173c4,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s3_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S4_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x174f4,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s4_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S5_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17624,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s5_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S6_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17754,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s6_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP0_S7_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x17884,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s7_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S0_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18018,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s0_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S1_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18148,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s1_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S2_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18278,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s2_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S3_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x183a8,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s3_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S4_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x184d8,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s4_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S5_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18608,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s5_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S6_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18738,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s6_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_QUPV3_WRAP1_S7_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x18868,
    mnd_width: 16,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_QUPV3_WRAP0_S0_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s7_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_SDCC2_APPS_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x1400c,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_10,
    freq_tbl: &FTBL_GCC_SDCC2_APPS_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_sdcc2_apps_clk_src",
        parents: &GCC_PARENT_DATA_10,
        flags: 0,
    },
    ops: Rcg2Ops::Floor,
};
static GCC_SDCC4_APPS_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x1600c,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_SDCC4_APPS_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_sdcc4_apps_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Floor,
};
static GCC_TSIF_REF_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x36010,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_6,
    freq_tbl: &FTBL_GCC_TSIF_REF_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_tsif_ref_clk_src",
        parents: &GCC_PARENT_DATA_6,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_UFS_CARD_AXI_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7501c,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_CARD_AXI_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_card_axi_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_CARD_ICE_CORE_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7505c,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_CARD_ICE_CORE_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_card_ice_core_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_CARD_PHY_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x75090,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_4,
    freq_tbl: &FTBL_GCC_CPUSS_RBCPR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_card_phy_aux_clk_src",
        parents: &GCC_PARENT_DATA_4,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x75074,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_card_unipro_core_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_PHY_AXI_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7701c,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_PHY_AXI_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_phy_axi_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_PHY_ICE_CORE_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7705c,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_CARD_ICE_CORE_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_phy_ice_core_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_PHY_PHY_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x77090,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_4,
    freq_tbl: &FTBL_GCC_PCIE_0_AUX_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_phy_phy_aux_clk_src",
        parents: &GCC_PARENT_DATA_4,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_UFS_PHY_UNIPRO_CORE_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x77074,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_ufs_phy_unipro_core_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_USB30_PRIM_MASTER_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0xf018,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_USB30_PRIM_MASTER_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb30_prim_master_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0xf030,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb30_prim_mock_utmi_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_USB30_SEC_MASTER_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x10018,
    mnd_width: 8,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_USB30_PRIM_MASTER_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb30_sec_master_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_USB30_SEC_MOCK_UTMI_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x10030,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_0,
    freq_tbl: &FTBL_GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb30_sec_mock_utmi_clk_src",
        parents: &GCC_PARENT_DATA_0,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_USB3_PRIM_PHY_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0xf05c,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_2,
    freq_tbl: &FTBL_GCC_CPUSS_RBCPR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb3_prim_phy_aux_clk_src",
        parents: &GCC_PARENT_DATA_2,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_USB3_SEC_PHY_AUX_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x1005c,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_2,
    freq_tbl: &FTBL_GCC_CPUSS_RBCPR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_usb3_sec_phy_aux_clk_src",
        parents: &GCC_PARENT_DATA_2,
        flags: 0,
    },
    ops: Rcg2Ops::Shared,
};
static GCC_VS_CTRL_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7a030,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_3,
    freq_tbl: &FTBL_GCC_CPUSS_RBCPR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_vs_ctrl_clk_src",
        parents: &GCC_PARENT_DATA_3,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};
static GCC_VSENSOR_CLK_SRC: Rcg2Desc = Rcg2Desc {
    cmd_rcgr: 0x7a018,
    mnd_width: 0,
    hid_width: 5,
    safe_src_index: 0,
    parent_map: &GCC_PARENT_MAP_3,
    freq_tbl: &FTBL_GCC_VSENSOR_CLK_SRC,
    cfg_off: 0,
    hw_clk_ctrl: false,
    init: InitDesc {
        name: "gcc_vsensor_clk_src",
        parents: &GCC_PARENT_DATA_8,
        flags: 0,
    },
    ops: Rcg2Ops::Normal,
};

static GCC_AGGRE_NOC_PCIE_TBU_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x90014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x90014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_aggre_noc_pcie_tbu_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_AGGRE_UFS_CARD_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x82028,
    halt_reg: 0x82028,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x82028,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_aggre_ufs_card_axi_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_card_axi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_AGGRE_UFS_PHY_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x82024,
    halt_reg: 0x82024,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x82024,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_aggre_ufs_phy_axi_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_phy_axi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_AGGRE_USB3_PRIM_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8201c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8201c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_aggre_usb3_prim_axi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_prim_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_AGGRE_USB3_SEC_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x82020,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x82020,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_aggre_usb3_sec_axi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_sec_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_APC_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a050,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a050,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_apc_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_BOOT_ROM_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x38004,
    halt_reg: 0x38004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 10,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_boot_rom_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_CAMERA_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb008,
    halt_reg: 0xb008,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_camera_ahb_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_CAMERA_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb020,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb020,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_camera_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_CAMERA_XO_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb02c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb02c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_camera_xo_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_CE1_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x4100c,
    halt_reg: 0x4100c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 3,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ce1_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_CE1_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x41008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 4,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ce1_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_CE1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x41004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 5,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ce1_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_CFG_NOC_USB3_PRIM_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x502c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x502c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cfg_noc_usb3_prim_axi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_prim_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_CFG_NOC_USB3_SEC_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x5030,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5030,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cfg_noc_usb3_sec_axi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_sec_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_CPUSS_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x48000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 21,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cpuss_ahb_clk",
        parents: &[ParentDesc::Hw("gcc_cpuss_ahb_clk_src")],
        flags: CLK_SET_RATE_PARENT | CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_CPUSS_RBCPR_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x48008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x48008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cpuss_rbcpr_clk",
        parents: &[ParentDesc::Hw("gcc_cpuss_rbcpr_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_DDRSS_GPU_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x44038,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x44038,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ddrss_gpu_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_DISP_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb00c,
    halt_reg: 0xb00c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb00c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_disp_ahb_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_DISP_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb024,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb024,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_disp_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_DISP_GPLL0_CLK_SRC: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_DELAY,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 18,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_disp_gpll0_clk_src",
        parents: &[ParentDesc::Hw("gpll0")],
        flags: 0,
    },
    ops: BranchOps::Branch2Aon,
};
static GCC_DISP_GPLL0_DIV_CLK_SRC: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_DELAY,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 19,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_disp_gpll0_div_clk_src",
        parents: &[ParentDesc::Hw("gpll0_out_even")],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_DISP_XO_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb030,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb030,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_disp_xo_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_GP1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x64000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x64000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gp1_clk",
        parents: &[ParentDesc::Hw("gcc_gp1_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_GP2_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x65000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x65000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gp2_clk",
        parents: &[ParentDesc::Hw("gcc_gp2_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_GP3_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x66000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x66000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gp3_clk",
        parents: &[ParentDesc::Hw("gcc_gp3_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_CFG_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x71004,
    halt_reg: 0x71004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x71004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_cfg_ahb_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_GPLL0_CLK_SRC: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_DELAY,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 15,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_gpll0_clk_src",
        parents: &[ParentDesc::Hw("gpll0")],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_GPLL0_DIV_CLK_SRC: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_DELAY,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 16,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_gpll0_div_clk_src",
        parents: &[ParentDesc::Hw("gpll0_out_even")],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_IREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c010,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_iref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_MEMNOC_GFX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7100c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7100c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_memnoc_gfx_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_SNOC_DVM_GFX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x71018,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x71018,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_snoc_dvm_gfx_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_GPU_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a04c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a04c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_gpu_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_AXIS2_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8a008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8a008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_axis2_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_CFG_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x8a000,
    halt_reg: 0x8a000,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8a000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_cfg_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_GPLL0_DIV_CLK_SRC: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_DELAY,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 17,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_gpll0_div_clk_src",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_MFAB_AXIS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x8a004,
    halt_reg: 0x8a004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8a004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_mfab_axis_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_Q6_MEMNOC_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8a154,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8a154,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_q6_memnoc_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_SNOC_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8a150,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8a150,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_snoc_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_MSS_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a048,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a048,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_mss_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x6b01c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 3,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_aux_clk",
        parents: &[ParentDesc::Hw("gcc_pcie_0_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_CFG_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x6b018,
    halt_reg: 0x6b018,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 2,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_cfg_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c00c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c00c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_MSTR_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x6b014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 1,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_mstr_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_PIPE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 4,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_pipe_clk",
        parents: &[ParentDesc::Fw {
            fw_name: "pcie_0_pipe_clk",
            name: "pcie_0_pipe_clk",
        }],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_SLV_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x6b010,
    halt_reg: 0x6b010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_slv_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_0_SLV_Q2A_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x6b00c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 5,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_0_slv_q2a_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8d01c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 29,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_aux_clk",
        parents: &[ParentDesc::Hw("gcc_pcie_1_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_CFG_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x8d018,
    halt_reg: 0x8d018,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 28,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_cfg_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c02c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c02c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_MSTR_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8d014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 27,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_mstr_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_PIPE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 30,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_pipe_clk",
        parents: &[ParentDesc::Fw {
            fw_name: "pcie_1_pipe_clk",
            name: "pcie_1_pipe_clk",
        }],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_SLV_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x8d010,
    halt_reg: 0x8d010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 26,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_slv_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_1_SLV_Q2A_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8d00c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 25,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_1_slv_q2a_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_PHY_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x6f004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x6f004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_phy_aux_clk",
        parents: &[ParentDesc::Hw("gcc_pcie_0_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PCIE_PHY_REFGEN_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x6f02c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x6f02c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pcie_phy_refgen_clk",
        parents: &[ParentDesc::Hw("gcc_pcie_phy_refgen_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PDM2_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x3300c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x3300c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pdm2_clk",
        parents: &[ParentDesc::Hw("gcc_pdm2_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_PDM_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x33004,
    halt_reg: 0x33004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x33004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pdm_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PDM_XO4_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x33008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x33008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_pdm_xo4_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_PRNG_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x34004,
    halt_reg: 0x34004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 13,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_prng_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QMIP_CAMERA_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb014,
    halt_reg: 0xb014,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qmip_camera_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QMIP_DISP_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb018,
    halt_reg: 0xb018,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb018,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qmip_disp_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QMIP_VIDEO_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb010,
    halt_reg: 0xb010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qmip_video_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QSPI_CNOC_PERIPH_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x4b000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x4b000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qspi_cnoc_periph_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QSPI_CORE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x4b004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x4b004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qspi_core_clk",
        parents: &[ParentDesc::Hw("gcc_qspi_core_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17030,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 10,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s0_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s0_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17160,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 11,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s1_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s1_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S2_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17290,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 12,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s2_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s2_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S3_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x173c0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 13,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s3_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s3_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S4_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x174f0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 14,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s4_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s4_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S5_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17620,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 15,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s5_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s5_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S6_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17750,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 16,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s6_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s6_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP0_S7_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17880,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 17,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap0_s7_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap0_s7_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 22,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s0_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s0_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18144,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 23,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s1_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s1_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S2_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18274,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 24,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s2_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s2_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S3_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x183a4,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 25,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s3_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s3_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S4_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x184d4,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 26,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s4_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s4_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S5_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18604,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 27,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s5_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s5_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S6_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18734,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 28,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s6_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s6_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP1_S7_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x18864,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 29,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap1_s7_clk",
        parents: &[ParentDesc::Hw("gcc_qupv3_wrap1_s7_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP_0_M_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x17004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 6,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap_0_m_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP_0_S_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x17008,
    halt_reg: 0x17008,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 7,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap_0_s_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP_1_M_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x1800c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 20,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap_1_m_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_QUPV3_WRAP_1_S_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x18010,
    halt_reg: 0x18010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x5200c,
        enable_mask: 1 << 21,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_qupv3_wrap_1_s_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_SDCC2_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x14008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x14008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_sdcc2_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_SDCC2_APPS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x14004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x14004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_sdcc2_apps_clk",
        parents: &[ParentDesc::Hw("gcc_sdcc2_apps_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_SDCC4_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x16008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x16008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_sdcc4_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_SDCC4_APPS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x16004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x16004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_sdcc4_apps_clk",
        parents: &[ParentDesc::Hw("gcc_sdcc4_apps_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_SYS_NOC_CPUSS_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x414c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_sys_noc_cpuss_ahb_clk",
        parents: &[ParentDesc::Hw("gcc_cpuss_ahb_clk_src")],
        flags: CLK_SET_RATE_PARENT | CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_TSIF_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x36004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x36004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_tsif_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_TSIF_INACTIVITY_TIMERS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x3600c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x3600c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_tsif_inactivity_timers_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_TSIF_REF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x36008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x36008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_tsif_ref_clk",
        parents: &[ParentDesc::Hw("gcc_tsif_ref_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x75010,
    halt_reg: 0x75010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x75010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x7500c,
    halt_reg: 0x7500c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7500c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_axi_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_card_axi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_ICE_CORE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x75058,
    halt_reg: 0x75058,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x75058,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_ice_core_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_card_ice_core_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_PHY_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x7508c,
    halt_reg: 0x7508c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7508c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_phy_aux_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_card_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_RX_SYMBOL_0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x75018,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_rx_symbol_0_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_RX_SYMBOL_1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x750a8,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_rx_symbol_1_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_TX_SYMBOL_0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x75014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_tx_symbol_0_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_CARD_UNIPRO_CORE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x75054,
    halt_reg: 0x75054,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x75054,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_card_unipro_core_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_card_unipro_core_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_MEM_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c000,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c000,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_mem_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x77010,
    halt_reg: 0x77010,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x77010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x7700c,
    halt_reg: 0x7700c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7700c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_axi_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_phy_axi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_ICE_CORE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x77058,
    halt_reg: 0x77058,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x77058,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_ice_core_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_phy_ice_core_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_PHY_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x7708c,
    halt_reg: 0x7708c,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7708c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_phy_aux_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_phy_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_RX_SYMBOL_0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x77018,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_rx_symbol_0_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_RX_SYMBOL_1_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x770a8,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_rx_symbol_1_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_TX_SYMBOL_0_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x77014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_tx_symbol_0_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_UFS_PHY_UNIPRO_CORE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x77054,
    halt_reg: 0x77054,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x77054,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_ufs_phy_unipro_core_clk",
        parents: &[ParentDesc::Hw("gcc_ufs_phy_unipro_core_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_PRIM_MASTER_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xf00c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf00c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_prim_master_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_prim_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_PRIM_MOCK_UTMI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xf014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_prim_mock_utmi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_prim_mock_utmi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_PRIM_SLEEP_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xf010,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_prim_sleep_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_SEC_MASTER_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x1000c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x1000c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_sec_master_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_sec_master_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_SEC_MOCK_UTMI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x10014,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x10014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_sec_mock_utmi_clk",
        parents: &[ParentDesc::Hw("gcc_usb30_sec_mock_utmi_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB30_SEC_SLEEP_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x10010,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x10010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb30_sec_sleep_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_PRIM_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_prim_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_PRIM_PHY_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xf04c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf04c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_prim_phy_aux_clk",
        parents: &[ParentDesc::Hw("gcc_usb3_prim_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_PRIM_PHY_COM_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xf050,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf050,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_prim_phy_com_aux_clk",
        parents: &[ParentDesc::Hw("gcc_usb3_prim_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_PRIM_PHY_PIPE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0xf054,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_prim_phy_pipe_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_SEC_CLKREF_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x8c028,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x8c028,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_sec_clkref_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_SEC_PHY_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x1004c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x1004c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_sec_phy_aux_clk",
        parents: &[ParentDesc::Hw("gcc_usb3_sec_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_SEC_PHY_COM_AUX_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x10050,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x10050,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_sec_phy_com_aux_clk",
        parents: &[ParentDesc::Hw("gcc_usb3_sec_phy_aux_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB3_SEC_PHY_PIPE_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT_SKIP,
    clkr: ClkRegmapDesc {
        enable_reg: 0x10054,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb3_sec_phy_pipe_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_USB_PHY_CFG_AHB2PHY_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x6a004,
    halt_reg: 0x6a004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x6a004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_usb_phy_cfg_ahb2phy_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_VDDA_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a00c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a00c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_vdda_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_VDDCX_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a004,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_vddcx_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_VDDMX_VS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a008,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a008,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_vddmx_vs_clk",
        parents: &[ParentDesc::Hw("gcc_vsensor_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_VIDEO_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0xb004,
    halt_reg: 0xb004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb004,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_video_ahb_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_VIDEO_AXI_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb01c,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb01c,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_video_axi_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_VIDEO_XO_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0xb028,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0xb028,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_video_xo_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_VS_CTRL_AHB_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x7a014,
    halt_reg: 0x7a014,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a014,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_vs_ctrl_ahb_clk",
        parents: &[],
        flags: 0,
    },
    ops: BranchOps::Branch2,
};
static GCC_VS_CTRL_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x7a010,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x7a010,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_vs_ctrl_clk",
        parents: &[ParentDesc::Hw("gcc_vs_ctrl_clk_src")],
        flags: CLK_SET_RATE_PARENT,
    },
    ops: BranchOps::Branch2,
};
static GCC_CPUSS_DVM_BUS_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0,
    halt_reg: 0x48190,
    hwcg_bit: 0,
    halt_bit: 0,
    halt_check: BRANCH_HALT,
    clkr: ClkRegmapDesc {
        enable_reg: 0x48190,
        enable_mask: 1 << 0,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cpuss_dvm_bus_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};
static GCC_CPUSS_GNOC_CLK: BranchDesc = BranchDesc {
    hwcg_reg: 0x48004,
    halt_reg: 0x48004,
    hwcg_bit: 1,
    halt_bit: 0,
    halt_check: BRANCH_HALT_VOTED,
    clkr: ClkRegmapDesc {
        enable_reg: 0x52004,
        enable_mask: 1 << 22,
        enable_is_inverted: false,
    },
    init: InitDesc {
        name: "gcc_cpuss_gnoc_clk",
        parents: &[],
        flags: CLK_IS_CRITICAL,
    },
    ops: BranchOps::Branch2,
};

static GCC_SDM845_CLOCKS: [Option<QcomClk>; 190] = [
    // GCC_AGGRE_NOC_PCIE_TBU_CLK
    Some(QcomClk::Branch(&GCC_AGGRE_NOC_PCIE_TBU_CLK)),
    // GCC_AGGRE_UFS_CARD_AXI_CLK
    Some(QcomClk::Branch(&GCC_AGGRE_UFS_CARD_AXI_CLK)),
    // GCC_AGGRE_UFS_PHY_AXI_CLK
    Some(QcomClk::Branch(&GCC_AGGRE_UFS_PHY_AXI_CLK)),
    // GCC_AGGRE_USB3_PRIM_AXI_CLK
    Some(QcomClk::Branch(&GCC_AGGRE_USB3_PRIM_AXI_CLK)),
    // GCC_AGGRE_USB3_SEC_AXI_CLK
    Some(QcomClk::Branch(&GCC_AGGRE_USB3_SEC_AXI_CLK)),
    // GCC_BOOT_ROM_AHB_CLK
    Some(QcomClk::Branch(&GCC_BOOT_ROM_AHB_CLK)),
    // GCC_CAMERA_AHB_CLK
    Some(QcomClk::Branch(&GCC_CAMERA_AHB_CLK)),
    // GCC_CAMERA_AXI_CLK
    Some(QcomClk::Branch(&GCC_CAMERA_AXI_CLK)),
    // GCC_CAMERA_XO_CLK
    Some(QcomClk::Branch(&GCC_CAMERA_XO_CLK)),
    // GCC_CE1_AHB_CLK
    Some(QcomClk::Branch(&GCC_CE1_AHB_CLK)),
    // GCC_CE1_AXI_CLK
    Some(QcomClk::Branch(&GCC_CE1_AXI_CLK)),
    // GCC_CE1_CLK
    Some(QcomClk::Branch(&GCC_CE1_CLK)),
    // GCC_CFG_NOC_USB3_PRIM_AXI_CLK
    Some(QcomClk::Branch(&GCC_CFG_NOC_USB3_PRIM_AXI_CLK)),
    // GCC_CFG_NOC_USB3_SEC_AXI_CLK
    Some(QcomClk::Branch(&GCC_CFG_NOC_USB3_SEC_AXI_CLK)),
    // GCC_CPUSS_AHB_CLK
    Some(QcomClk::Branch(&GCC_CPUSS_AHB_CLK)),
    // GCC_CPUSS_AHB_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_CPUSS_AHB_CLK_SRC)),
    // GCC_CPUSS_RBCPR_CLK
    Some(QcomClk::Branch(&GCC_CPUSS_RBCPR_CLK)),
    // GCC_CPUSS_RBCPR_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_CPUSS_RBCPR_CLK_SRC)),
    // GCC_DDRSS_GPU_AXI_CLK
    Some(QcomClk::Branch(&GCC_DDRSS_GPU_AXI_CLK)),
    // GCC_DISP_AHB_CLK
    Some(QcomClk::Branch(&GCC_DISP_AHB_CLK)),
    // GCC_DISP_AXI_CLK
    Some(QcomClk::Branch(&GCC_DISP_AXI_CLK)),
    // GCC_DISP_GPLL0_CLK_SRC
    Some(QcomClk::Branch(&GCC_DISP_GPLL0_CLK_SRC)),
    // GCC_DISP_GPLL0_DIV_CLK_SRC
    Some(QcomClk::Branch(&GCC_DISP_GPLL0_DIV_CLK_SRC)),
    // GCC_DISP_XO_CLK
    Some(QcomClk::Branch(&GCC_DISP_XO_CLK)),
    // GCC_GP1_CLK
    Some(QcomClk::Branch(&GCC_GP1_CLK)),
    // GCC_GP1_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_GP1_CLK_SRC)),
    // GCC_GP2_CLK
    Some(QcomClk::Branch(&GCC_GP2_CLK)),
    // GCC_GP2_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_GP2_CLK_SRC)),
    // GCC_GP3_CLK
    Some(QcomClk::Branch(&GCC_GP3_CLK)),
    // GCC_GP3_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_GP3_CLK_SRC)),
    // GCC_GPU_CFG_AHB_CLK
    Some(QcomClk::Branch(&GCC_GPU_CFG_AHB_CLK)),
    // GCC_GPU_GPLL0_CLK_SRC
    Some(QcomClk::Branch(&GCC_GPU_GPLL0_CLK_SRC)),
    // GCC_GPU_GPLL0_DIV_CLK_SRC
    Some(QcomClk::Branch(&GCC_GPU_GPLL0_DIV_CLK_SRC)),
    // GCC_GPU_MEMNOC_GFX_CLK
    Some(QcomClk::Branch(&GCC_GPU_MEMNOC_GFX_CLK)),
    // GCC_GPU_SNOC_DVM_GFX_CLK
    Some(QcomClk::Branch(&GCC_GPU_SNOC_DVM_GFX_CLK)),
    // GCC_MSS_AXIS2_CLK
    Some(QcomClk::Branch(&GCC_MSS_AXIS2_CLK)),
    // GCC_MSS_CFG_AHB_CLK
    Some(QcomClk::Branch(&GCC_MSS_CFG_AHB_CLK)),
    // GCC_MSS_GPLL0_DIV_CLK_SRC
    Some(QcomClk::Branch(&GCC_MSS_GPLL0_DIV_CLK_SRC)),
    // GCC_MSS_MFAB_AXIS_CLK
    Some(QcomClk::Branch(&GCC_MSS_MFAB_AXIS_CLK)),
    // GCC_MSS_Q6_MEMNOC_AXI_CLK
    Some(QcomClk::Branch(&GCC_MSS_Q6_MEMNOC_AXI_CLK)),
    // GCC_MSS_SNOC_AXI_CLK
    Some(QcomClk::Branch(&GCC_MSS_SNOC_AXI_CLK)),
    // GCC_PCIE_0_AUX_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_AUX_CLK)),
    // GCC_PCIE_0_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_PCIE_0_AUX_CLK_SRC)),
    // GCC_PCIE_0_CFG_AHB_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_CFG_AHB_CLK)),
    // GCC_PCIE_0_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_CLKREF_CLK)),
    // GCC_PCIE_0_MSTR_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_MSTR_AXI_CLK)),
    // GCC_PCIE_0_PIPE_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_PIPE_CLK)),
    // GCC_PCIE_0_SLV_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_SLV_AXI_CLK)),
    // GCC_PCIE_0_SLV_Q2A_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_0_SLV_Q2A_AXI_CLK)),
    // GCC_PCIE_1_AUX_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_AUX_CLK)),
    // GCC_PCIE_1_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_PCIE_1_AUX_CLK_SRC)),
    // GCC_PCIE_1_CFG_AHB_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_CFG_AHB_CLK)),
    // GCC_PCIE_1_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_CLKREF_CLK)),
    // GCC_PCIE_1_MSTR_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_MSTR_AXI_CLK)),
    // GCC_PCIE_1_PIPE_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_PIPE_CLK)),
    // GCC_PCIE_1_SLV_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_SLV_AXI_CLK)),
    // GCC_PCIE_1_SLV_Q2A_AXI_CLK
    Some(QcomClk::Branch(&GCC_PCIE_1_SLV_Q2A_AXI_CLK)),
    // GCC_PCIE_PHY_AUX_CLK
    Some(QcomClk::Branch(&GCC_PCIE_PHY_AUX_CLK)),
    // GCC_PCIE_PHY_REFGEN_CLK
    Some(QcomClk::Branch(&GCC_PCIE_PHY_REFGEN_CLK)),
    // GCC_PCIE_PHY_REFGEN_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_PCIE_PHY_REFGEN_CLK_SRC)),
    // GCC_PDM2_CLK
    Some(QcomClk::Branch(&GCC_PDM2_CLK)),
    // GCC_PDM2_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_PDM2_CLK_SRC)),
    // GCC_PDM_AHB_CLK
    Some(QcomClk::Branch(&GCC_PDM_AHB_CLK)),
    // GCC_PDM_XO4_CLK
    Some(QcomClk::Branch(&GCC_PDM_XO4_CLK)),
    // GCC_PRNG_AHB_CLK
    Some(QcomClk::Branch(&GCC_PRNG_AHB_CLK)),
    // GCC_QMIP_CAMERA_AHB_CLK
    Some(QcomClk::Branch(&GCC_QMIP_CAMERA_AHB_CLK)),
    // GCC_QMIP_DISP_AHB_CLK
    Some(QcomClk::Branch(&GCC_QMIP_DISP_AHB_CLK)),
    // GCC_QMIP_VIDEO_AHB_CLK
    Some(QcomClk::Branch(&GCC_QMIP_VIDEO_AHB_CLK)),
    // GCC_QUPV3_WRAP0_S0_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S0_CLK)),
    // GCC_QUPV3_WRAP0_S0_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S0_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S1_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S1_CLK)),
    // GCC_QUPV3_WRAP0_S1_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S1_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S2_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S2_CLK)),
    // GCC_QUPV3_WRAP0_S2_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S2_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S3_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S3_CLK)),
    // GCC_QUPV3_WRAP0_S3_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S3_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S4_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S4_CLK)),
    // GCC_QUPV3_WRAP0_S4_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S4_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S5_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S5_CLK)),
    // GCC_QUPV3_WRAP0_S5_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S5_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S6_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S6_CLK)),
    // GCC_QUPV3_WRAP0_S6_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S6_CLK_SRC)),
    // GCC_QUPV3_WRAP0_S7_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP0_S7_CLK)),
    // GCC_QUPV3_WRAP0_S7_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP0_S7_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S0_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S0_CLK)),
    // GCC_QUPV3_WRAP1_S0_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S0_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S1_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S1_CLK)),
    // GCC_QUPV3_WRAP1_S1_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S1_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S2_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S2_CLK)),
    // GCC_QUPV3_WRAP1_S2_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S2_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S3_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S3_CLK)),
    // GCC_QUPV3_WRAP1_S3_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S3_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S4_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S4_CLK)),
    // GCC_QUPV3_WRAP1_S4_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S4_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S5_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S5_CLK)),
    // GCC_QUPV3_WRAP1_S5_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S5_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S6_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S6_CLK)),
    // GCC_QUPV3_WRAP1_S6_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S6_CLK_SRC)),
    // GCC_QUPV3_WRAP1_S7_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP1_S7_CLK)),
    // GCC_QUPV3_WRAP1_S7_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QUPV3_WRAP1_S7_CLK_SRC)),
    // GCC_QUPV3_WRAP_0_M_AHB_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP_0_M_AHB_CLK)),
    // GCC_QUPV3_WRAP_0_S_AHB_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP_0_S_AHB_CLK)),
    // GCC_QUPV3_WRAP_1_M_AHB_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP_1_M_AHB_CLK)),
    // GCC_QUPV3_WRAP_1_S_AHB_CLK
    Some(QcomClk::Branch(&GCC_QUPV3_WRAP_1_S_AHB_CLK)),
    // GCC_SDCC2_AHB_CLK
    Some(QcomClk::Branch(&GCC_SDCC2_AHB_CLK)),
    // GCC_SDCC2_APPS_CLK
    Some(QcomClk::Branch(&GCC_SDCC2_APPS_CLK)),
    // GCC_SDCC2_APPS_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_SDCC2_APPS_CLK_SRC)),
    // GCC_SDCC4_AHB_CLK
    Some(QcomClk::Branch(&GCC_SDCC4_AHB_CLK)),
    // GCC_SDCC4_APPS_CLK
    Some(QcomClk::Branch(&GCC_SDCC4_APPS_CLK)),
    // GCC_SDCC4_APPS_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_SDCC4_APPS_CLK_SRC)),
    // GCC_SYS_NOC_CPUSS_AHB_CLK
    Some(QcomClk::Branch(&GCC_SYS_NOC_CPUSS_AHB_CLK)),
    // GCC_TSIF_AHB_CLK
    Some(QcomClk::Branch(&GCC_TSIF_AHB_CLK)),
    // GCC_TSIF_INACTIVITY_TIMERS_CLK
    Some(QcomClk::Branch(&GCC_TSIF_INACTIVITY_TIMERS_CLK)),
    // GCC_TSIF_REF_CLK
    Some(QcomClk::Branch(&GCC_TSIF_REF_CLK)),
    // GCC_TSIF_REF_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_TSIF_REF_CLK_SRC)),
    // GCC_UFS_CARD_AHB_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_AHB_CLK)),
    // GCC_UFS_CARD_AXI_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_AXI_CLK)),
    // GCC_UFS_CARD_AXI_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_CARD_AXI_CLK_SRC)),
    // GCC_UFS_CARD_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_CLKREF_CLK)),
    // GCC_UFS_CARD_ICE_CORE_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_ICE_CORE_CLK)),
    // GCC_UFS_CARD_ICE_CORE_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_CARD_ICE_CORE_CLK_SRC)),
    // GCC_UFS_CARD_PHY_AUX_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_PHY_AUX_CLK)),
    // GCC_UFS_CARD_PHY_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_CARD_PHY_AUX_CLK_SRC)),
    // GCC_UFS_CARD_RX_SYMBOL_0_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_RX_SYMBOL_0_CLK)),
    // GCC_UFS_CARD_RX_SYMBOL_1_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_RX_SYMBOL_1_CLK)),
    // GCC_UFS_CARD_TX_SYMBOL_0_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_TX_SYMBOL_0_CLK)),
    // GCC_UFS_CARD_UNIPRO_CORE_CLK
    Some(QcomClk::Branch(&GCC_UFS_CARD_UNIPRO_CORE_CLK)),
    // GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_CARD_UNIPRO_CORE_CLK_SRC)),
    // GCC_UFS_MEM_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_UFS_MEM_CLKREF_CLK)),
    // GCC_UFS_PHY_AHB_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_AHB_CLK)),
    // GCC_UFS_PHY_AXI_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_AXI_CLK)),
    // GCC_UFS_PHY_AXI_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_PHY_AXI_CLK_SRC)),
    // GCC_UFS_PHY_ICE_CORE_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_ICE_CORE_CLK)),
    // GCC_UFS_PHY_ICE_CORE_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_PHY_ICE_CORE_CLK_SRC)),
    // GCC_UFS_PHY_PHY_AUX_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_PHY_AUX_CLK)),
    // GCC_UFS_PHY_PHY_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_PHY_PHY_AUX_CLK_SRC)),
    // GCC_UFS_PHY_RX_SYMBOL_0_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_RX_SYMBOL_0_CLK)),
    // GCC_UFS_PHY_RX_SYMBOL_1_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_RX_SYMBOL_1_CLK)),
    // GCC_UFS_PHY_TX_SYMBOL_0_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_TX_SYMBOL_0_CLK)),
    // GCC_UFS_PHY_UNIPRO_CORE_CLK
    Some(QcomClk::Branch(&GCC_UFS_PHY_UNIPRO_CORE_CLK)),
    // GCC_UFS_PHY_UNIPRO_CORE_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_UFS_PHY_UNIPRO_CORE_CLK_SRC)),
    // GCC_USB30_PRIM_MASTER_CLK
    Some(QcomClk::Branch(&GCC_USB30_PRIM_MASTER_CLK)),
    // GCC_USB30_PRIM_MASTER_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB30_PRIM_MASTER_CLK_SRC)),
    // GCC_USB30_PRIM_MOCK_UTMI_CLK
    Some(QcomClk::Branch(&GCC_USB30_PRIM_MOCK_UTMI_CLK)),
    // GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB30_PRIM_MOCK_UTMI_CLK_SRC)),
    // GCC_USB30_PRIM_SLEEP_CLK
    Some(QcomClk::Branch(&GCC_USB30_PRIM_SLEEP_CLK)),
    // GCC_USB30_SEC_MASTER_CLK
    Some(QcomClk::Branch(&GCC_USB30_SEC_MASTER_CLK)),
    // GCC_USB30_SEC_MASTER_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB30_SEC_MASTER_CLK_SRC)),
    // GCC_USB30_SEC_MOCK_UTMI_CLK
    Some(QcomClk::Branch(&GCC_USB30_SEC_MOCK_UTMI_CLK)),
    // GCC_USB30_SEC_MOCK_UTMI_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB30_SEC_MOCK_UTMI_CLK_SRC)),
    // GCC_USB30_SEC_SLEEP_CLK
    Some(QcomClk::Branch(&GCC_USB30_SEC_SLEEP_CLK)),
    // GCC_USB3_PRIM_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_USB3_PRIM_CLKREF_CLK)),
    // GCC_USB3_PRIM_PHY_AUX_CLK
    Some(QcomClk::Branch(&GCC_USB3_PRIM_PHY_AUX_CLK)),
    // GCC_USB3_PRIM_PHY_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB3_PRIM_PHY_AUX_CLK_SRC)),
    // GCC_USB3_PRIM_PHY_COM_AUX_CLK
    Some(QcomClk::Branch(&GCC_USB3_PRIM_PHY_COM_AUX_CLK)),
    // GCC_USB3_PRIM_PHY_PIPE_CLK
    Some(QcomClk::Branch(&GCC_USB3_PRIM_PHY_PIPE_CLK)),
    // GCC_USB3_SEC_CLKREF_CLK
    Some(QcomClk::Branch(&GCC_USB3_SEC_CLKREF_CLK)),
    // GCC_USB3_SEC_PHY_AUX_CLK
    Some(QcomClk::Branch(&GCC_USB3_SEC_PHY_AUX_CLK)),
    // GCC_USB3_SEC_PHY_AUX_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_USB3_SEC_PHY_AUX_CLK_SRC)),
    // GCC_USB3_SEC_PHY_PIPE_CLK
    Some(QcomClk::Branch(&GCC_USB3_SEC_PHY_PIPE_CLK)),
    // GCC_USB3_SEC_PHY_COM_AUX_CLK
    Some(QcomClk::Branch(&GCC_USB3_SEC_PHY_COM_AUX_CLK)),
    // GCC_USB_PHY_CFG_AHB2PHY_CLK
    Some(QcomClk::Branch(&GCC_USB_PHY_CFG_AHB2PHY_CLK)),
    // GCC_VIDEO_AHB_CLK
    Some(QcomClk::Branch(&GCC_VIDEO_AHB_CLK)),
    // GCC_VIDEO_AXI_CLK
    Some(QcomClk::Branch(&GCC_VIDEO_AXI_CLK)),
    // GCC_VIDEO_XO_CLK
    Some(QcomClk::Branch(&GCC_VIDEO_XO_CLK)),
    // GPLL0
    Some(QcomClk::AlphaPll(&GPLL0)),
    // GPLL0_OUT_EVEN
    Some(QcomClk::AlphaPllPostdiv(&GPLL0_OUT_EVEN)),
    None,
    // GCC_GPU_IREF_CLK
    Some(QcomClk::Branch(&GCC_GPU_IREF_CLK)),
    None,
    None,
    None,
    None,
    None,
    // GCC_APC_VS_CLK
    Some(QcomClk::Branch(&GCC_APC_VS_CLK)),
    // GCC_GPU_VS_CLK
    Some(QcomClk::Branch(&GCC_GPU_VS_CLK)),
    // GCC_MSS_VS_CLK
    Some(QcomClk::Branch(&GCC_MSS_VS_CLK)),
    // GCC_VDDA_VS_CLK
    Some(QcomClk::Branch(&GCC_VDDA_VS_CLK)),
    // GCC_VDDCX_VS_CLK
    Some(QcomClk::Branch(&GCC_VDDCX_VS_CLK)),
    // GCC_VDDMX_VS_CLK
    Some(QcomClk::Branch(&GCC_VDDMX_VS_CLK)),
    // GCC_VS_CTRL_AHB_CLK
    Some(QcomClk::Branch(&GCC_VS_CTRL_AHB_CLK)),
    // GCC_VS_CTRL_CLK
    Some(QcomClk::Branch(&GCC_VS_CTRL_CLK)),
    // GCC_VS_CTRL_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_VS_CTRL_CLK_SRC)),
    // GCC_VSENSOR_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_VSENSOR_CLK_SRC)),
    // GPLL4
    Some(QcomClk::AlphaPll(&GPLL4)),
    // GCC_CPUSS_DVM_BUS_CLK
    Some(QcomClk::Branch(&GCC_CPUSS_DVM_BUS_CLK)),
    // GCC_CPUSS_GNOC_CLK
    Some(QcomClk::Branch(&GCC_CPUSS_GNOC_CLK)),
    // GCC_QSPI_CORE_CLK_SRC
    Some(QcomClk::Rcg2(&GCC_QSPI_CORE_CLK_SRC)),
    // GCC_QSPI_CORE_CLK
    Some(QcomClk::Branch(&GCC_QSPI_CORE_CLK)),
    // GCC_QSPI_CNOC_PERIPH_AHB_CLK
    Some(QcomClk::Branch(&GCC_QSPI_CNOC_PERIPH_AHB_CLK)),
];

static GCC_SDM845_RESETS: [QcomResetMap; 26] = [
    QcomResetMap::new(0xb000, 0),  // GCC_MMSS_BCR
    QcomResetMap::new(0x6b000, 0), // GCC_PCIE_0_BCR
    QcomResetMap::new(0x8d000, 0), // GCC_PCIE_1_BCR
    QcomResetMap::new(0x6f000, 0), // GCC_PCIE_PHY_BCR
    QcomResetMap::new(0x33000, 0), // GCC_PDM_BCR
    QcomResetMap::new(0x34000, 0), // GCC_PRNG_BCR
    QcomResetMap::new(0x17000, 0), // GCC_QUPV3_WRAPPER_0_BCR
    QcomResetMap::new(0x18000, 0), // GCC_QUPV3_WRAPPER_1_BCR
    QcomResetMap::new(0x12000, 0), // GCC_QUSB2PHY_PRIM_BCR
    QcomResetMap::new(0x12004, 0), // GCC_QUSB2PHY_SEC_BCR
    QcomResetMap::new(0x14000, 0), // GCC_SDCC2_BCR
    QcomResetMap::new(0x16000, 0), // GCC_SDCC4_BCR
    QcomResetMap::new(0x36000, 0), // GCC_TSIF_BCR
    QcomResetMap::new(0x75000, 0), // GCC_UFS_CARD_BCR
    QcomResetMap::new(0x77000, 0), // GCC_UFS_PHY_BCR
    QcomResetMap::new(0xf000, 0),  // GCC_USB30_PRIM_BCR
    QcomResetMap::new(0x10000, 0), // GCC_USB30_SEC_BCR
    QcomResetMap::new(0x50000, 0), // GCC_USB3_PHY_PRIM_BCR
    QcomResetMap::new(0x50004, 0), // GCC_USB3PHY_PHY_PRIM_BCR
    QcomResetMap::new(0x50008, 0), // GCC_USB3_DP_PHY_PRIM_BCR
    QcomResetMap::new(0x5000c, 0), // GCC_USB3_PHY_SEC_BCR
    QcomResetMap::new(0x50010, 0), // GCC_USB3PHY_PHY_SEC_BCR
    QcomResetMap::new(0x50014, 0), // GCC_USB3_DP_PHY_SEC_BCR
    QcomResetMap::new(0x6a000, 0), // GCC_USB_PHY_CFG_AHB2PHY_BCR
    QcomResetMap::new(0x6c01c, 0), // GCC_PCIE_0_PHY_BCR
    QcomResetMap::new(0x8e01c, 0), // GCC_PCIE_1_PHY_BCR
];

static GCC_SDM845_GDSCS: [Option<GdscDesc>; 13] = [
    // PCIE_0_GDSC
    Some(GdscDesc {
        gdscr: 0x6b004,
        name: "pcie_0_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // PCIE_1_GDSC
    Some(GdscDesc {
        gdscr: 0x8d004,
        name: "pcie_1_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // UFS_CARD_GDSC
    Some(GdscDesc {
        gdscr: 0x75004,
        name: "ufs_card_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // UFS_PHY_GDSC
    Some(GdscDesc {
        gdscr: 0x77004,
        name: "ufs_phy_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // USB30_PRIM_GDSC
    Some(GdscDesc {
        gdscr: 0xf004,
        name: "usb30_prim_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // USB30_SEC_GDSC
    Some(GdscDesc {
        gdscr: 0x10004,
        name: "usb30_sec_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: POLL_CFG_GDSCR,
    }),
    // HLOS1_VOTE_AGGRE_NOC_MMU_AUDIO_TBU_GDSC
    Some(GdscDesc {
        gdscr: 0x7d030,
        name: "hlos1_vote_aggre_noc_mmu_audio_tbu_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_AGGRE_NOC_MMU_PCIE_TBU_GDSC
    Some(GdscDesc {
        gdscr: 0x7d03c,
        name: "hlos1_vote_aggre_noc_mmu_pcie_tbu_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_AGGRE_NOC_MMU_TBU1_GDSC
    Some(GdscDesc {
        gdscr: 0x7d034,
        name: "hlos1_vote_aggre_noc_mmu_tbu1_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_AGGRE_NOC_MMU_TBU2_GDSC
    Some(GdscDesc {
        gdscr: 0x7d038,
        name: "hlos1_vote_aggre_noc_mmu_tbu2_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_MMNOC_MMU_TBU_HF0_GDSC
    Some(GdscDesc {
        gdscr: 0x7d040,
        name: "hlos1_vote_mmnoc_mmu_tbu_hf0_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_MMNOC_MMU_TBU_HF1_GDSC
    Some(GdscDesc {
        gdscr: 0x7d048,
        name: "hlos1_vote_mmnoc_mmu_tbu_hf1_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
    // HLOS1_VOTE_MMNOC_MMU_TBU_SF_GDSC
    Some(GdscDesc {
        gdscr: 0x7d044,
        name: "hlos1_vote_mmnoc_mmu_tbu_sf_gdsc",
        pwrsts: PWRSTS_OFF_ON,
        flags: VOTABLE,
    }),
];

static GCC_DFS_CLOCKS: [&str; 16] = [
    "gcc_qupv3_wrap0_s0_clk_src",
    "gcc_qupv3_wrap0_s1_clk_src",
    "gcc_qupv3_wrap0_s2_clk_src",
    "gcc_qupv3_wrap0_s3_clk_src",
    "gcc_qupv3_wrap0_s4_clk_src",
    "gcc_qupv3_wrap0_s5_clk_src",
    "gcc_qupv3_wrap0_s6_clk_src",
    "gcc_qupv3_wrap0_s7_clk_src",
    "gcc_qupv3_wrap1_s0_clk_src",
    "gcc_qupv3_wrap1_s1_clk_src",
    "gcc_qupv3_wrap1_s2_clk_src",
    "gcc_qupv3_wrap1_s3_clk_src",
    "gcc_qupv3_wrap1_s4_clk_src",
    "gcc_qupv3_wrap1_s5_clk_src",
    "gcc_qupv3_wrap1_s6_clk_src",
    "gcc_qupv3_wrap1_s7_clk_src",
];

// regmap_config: max_register.
const GCC_SDM845_MAX_REGISTER: u32 = 0x182090;

static GCC_SDM845_DESC: QcomCcDesc = QcomCcDesc {
    clks: &GCC_SDM845_CLOCKS,
    resets: &GCC_SDM845_RESETS,
    gdscs: &GCC_SDM845_GDSCS,
    dfs_rcgs: &GCC_DFS_CLOCKS,
    max_register: GCC_SDM845_MAX_REGISTER,
};

kernel::of_device_table!(
    GCC_SDM845_MATCH_TABLE,
    &'static QcomCcDesc,
    [(of::DeviceId::new(c"qcom,gcc-sdm845"), &GCC_SDM845_DESC)]
);

struct GccSdm845Driver;

impl platform::Driver for GccSdm845Driver {
    type IdInfo = &'static QcomCcDesc;
    type Data<'bound> = QcomCc;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&GCC_SDM845_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<QcomCc, Error> + 'bound {
        let dev = pdev.as_ref();
        let desc: &'static QcomCcDesc = id_info.ok_or(ENODEV)?;
        let node = dev.fwnode().ok_or(ENODEV)?;

        // qcom_cc_map.
        let base = pdev.io_request_by_index(0).ok_or(EINVAL)?.iomap()?;
        let regmap = Regmap::init_mmio(base.into_devres()?, desc.max_register);

        // Disable the GPLL0 active input to MMSS and GPU via MISC registers.
        regmap.update_bits(0x09ffc, 0x3, 0x3)?;
        regmap.update_bits(0x71028, 0x3, 0x3)?;

        // The domain the bus attached the controller to (Linux's
        // dev->pm_domain), which its GDSCs become subdomains of.
        let parent = if pm_domain::count(node) == 1 {
            Some(pm_domain::of_get(node, 0)?)
        } else {
            None
        };
        qcom_cc_really_probe(node, desc, &regmap, parent.as_ref())
    }
}

kernel::module_platform_driver! {
    type: GccSdm845Driver,
    name: "gcc-sdm845",
    authors: ["The Linux Foundation"],
    description: "QTI GCC SDM845 Driver",
    license: "GPL v2",
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::collections::BTreeSet;

    use kernel::clk::provider::{lookup, of_clk_get};
    use kernel::clk::{Clk, Hertz, fixed};
    use kernel::device::property::FwNode;
    use kernel::io::fake;
    use kernel::platform::Bus;
    use kernel::reset::ResetControl;
    use kernel::testing::FdtBuilder;

    use super::*;

    const GCC: usize = 0x10_0000;

    /// The GCC's registers, as far as its drivers look at them: an RCG's
    /// update completes at once, a branch's CLK_OFF follows its enable
    /// bit, and a power switch's status follows its collapse bit.
    fn fake_gcc() -> std::sync::Arc<fake::Region> {
        let mut rcgs = BTreeSet::new();
        let mut cbcrs = BTreeSet::new();
        for clk in GCC_SDM845_CLOCKS.iter().flatten() {
            match clk {
                QcomClk::Rcg2(rcg) => {
                    rcgs.insert(rcg.cmd_rcgr as usize);
                }
                QcomClk::Branch(br) if br.clkr.enable_reg == br.halt_reg => {
                    cbcrs.insert(br.halt_reg as usize);
                }
                _ => {}
            }
        }
        let gdscs: Vec<(usize, bool)> = GCC_SDM845_GDSCS
            .iter()
            .flatten()
            .map(|gdsc| (gdsc.gdscr as usize, gdsc.flags & POLL_CFG_GDSCR != 0))
            .collect();

        let region = fake::add(GCC, 0x1f_0000);
        // GPLL0 and GPLL4 are voted for and running; GPLL0 at 600 MHz
        // (L 31, alpha 0.25), its even output divided by two.
        for pll in [0x0, 0x7_6000] {
            region.set(pll, 4, 1 << 20 | 1 << 30 | 1 << 31);
        }
        region.set(0x04, 4, 0x1f);
        region.set(0x38, 4, 0x4000);
        region.set(0x0c, 4, 0x1 << 8);
        // The boot loader left the USB controller's clock at GPLL0 / 4
        // and its power switch on.
        region.set(0xf01c, 4, 1 << 8 | 7);
        region.set(0xf008, 4, 1 << 16);
        region.set_model(Box::new(move |region, offset, _, write| {
            // The QSPI clocks are protected on the test's machine, as on
            // the OnePlus 6, where touching them hangs.
            assert!(
                !(0x4b000..0x4c000).contains(&offset),
                "a protected clock's register at {offset:#x} was touched"
            );
            let value = write? as u32;
            if rcgs.contains(&offset) {
                // CMD_UPDATE completes.
                region.set(offset, 4, u64::from(value & !1));
            } else if cbcrs.contains(&offset) {
                let off = if value & 1 != 0 { 0 } else { 1 << 31 };
                region.set(offset, 4, u64::from(value & !(1 << 31) | off));
            } else if let Some(&(_, poll_cfg)) = gdscs.iter().find(|(gdscr, _)| *gdscr == offset) {
                let collapsed = value & 1 != 0;
                if poll_cfg {
                    let status = if collapsed { 1 << 15 } else { 1 << 16 };
                    region.set(offset + 4, 4, status);
                    region.set(offset, 4, u64::from(value));
                } else {
                    let on = if collapsed { 0 } else { 1 << 31 };
                    region.set(offset, 4, u64::from(value & !(1 << 31) | on));
                }
            } else {
                return None;
            }
            Some(0)
        }));
        region
    }

    fn gcc_tree() -> kestrel_core::fdt::Fdt<'static> {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        // Node paths differ from other tests' trees: clock providers are
        // found by path, and the tests share one registry.
        tree.begin("gcc-test-xo");
        tree.strings("compatible", &["fixed-clock"]);
        tree.cells("clock-frequency", &[19_200_000]);
        tree.cells("#clock-cells", &[0]);
        tree.strings("clock-output-names", &["gcc_test_xo"]);
        tree.cells("phandle", &[1]);
        tree.end();
        tree.begin("gcc-test-sleep");
        tree.strings("compatible", &["fixed-clock"]);
        tree.cells("clock-frequency", &[32_764]);
        tree.cells("#clock-cells", &[0]);
        tree.strings("clock-output-names", &["gcc_test_sleep"]);
        tree.cells("phandle", &[2]);
        tree.end();
        tree.begin("clock-controller@100000");
        tree.strings("compatible", &["qcom,gcc-sdm845"]);
        tree.cells("reg", &[GCC as u32, 0x1f_0000]);
        tree.cells("clocks", &[1, 1, 2]);
        tree.strings("clock-names", &["bi_tcxo", "bi_tcxo_ao", "sleep_clk"]);
        // GCC_QSPI_CORE_CLK_SRC, GCC_QSPI_CORE_CLK and
        // GCC_QSPI_CNOC_PERIPH_AHB_CLK, as the OnePlus 6's tree has them.
        tree.cells("protected-clocks", &[187, 188, 189]);
        tree.cells("#clock-cells", &[1]);
        tree.cells("#reset-cells", &[1]);
        tree.cells("#power-domain-cells", &[1]);
        tree.cells("phandle", &[3]);
        tree.end();
        tree.begin("usb@a6f8800");
        tree.cells("clocks", &[3, 141]);
        tree.strings("clock-names", &["core"]);
        tree.cells("resets", &[3, 15]);
        tree.cells("power-domains", &[3, 4]);
        tree.end();
        tree.end();
        tree.finish()
    }

    #[test]
    fn the_gcc_clocks_powers_and_resets() {
        let region = fake_gcc();
        let tree = gcc_tree();
        let root = FwNode::root(tree).unwrap();
        assert_eq!(fixed::register_all(&root), 2);
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.populate(tree);
        THIS_MODULE.init_on(bus);
        assert!(
            bus.devices()
                .iter()
                .any(|(_, _, driver)| *driver == Some("gcc-sdm845"))
        );
        // The MISC registers' GPLL0 inputs are off.
        assert_eq!(region.get(0x09ffc, 4) & 3, 3);

        assert!(
            lookup("gcc_qspi_core_clk").is_none(),
            "a protected clock was registered"
        );
        assert!(lookup("gcc_qspi_core_clk_src").is_none());
        let rate = |name: &str| Clk::from_hw(&lookup(name).unwrap()).rate();
        assert_eq!(rate("gpll0"), Hertz::from_mhz(600));
        assert_eq!(rate("gpll0_out_even"), Hertz::from_mhz(300));

        // The shared RCG was parked on the crystal, and comes back when
        // its branch is enabled.
        assert_eq!(region.get(0xf01c, 4), 0);
        assert_eq!(rate("gcc_usb30_prim_master_clk_src"), Hertz::from_mhz(150));
        let usb = (*root.get_child_by_name(c"usb@a6f8800").unwrap()).clone();
        let core = Clk::from_hw(&of_clk_get(&usb, Some("core")).unwrap());
        assert_eq!(core.rate(), Hertz::from_mhz(150));
        core.prepare_enable().unwrap();
        assert_eq!(region.get(0xf01c, 4), 1 << 8 | 7);
        assert_eq!(region.get(0xf00c, 4) & (1 << 31 | 1), 1);
        core.disable_unprepare();
        assert_eq!(region.get(0xf00c, 4) >> 31, 1);

        // A serial engine's clock through its M/N counter: 300 MHz ×
        // 384 / 15625.
        let se = Clk::from_hw(&lookup("gcc_qupv3_wrap0_s0_clk").unwrap());
        se.prepare_enable().unwrap();
        se.set_rate(Hertz(7_372_800)).unwrap();
        assert_eq!(se.rate(), Hertz(7_372_800));
        assert_eq!(region.get(0x17038, 4), 2 << 12 | 6 << 8 | 1);
        assert_eq!(region.get(0x1703c, 4), 384);
        assert_eq!(
            region.get(0x17040, 4),
            u64::from(!(15625u32 - 384) & 0xffff)
        );
        assert_eq!(region.get(0x17044, 4), u64::from(!15625u32 & 0xffff));
        // Its enable is a vote in the shared register.
        assert_ne!(region.get(0x5200c, 4) & 1 << 10, 0);

        // The USB power switch was left on. It stays on, users or not,
        // until GCC's sync_state (the USB controller here has no driver,
        // so that is called by hand); then it goes off with its last user
        // and on again with the next.
        let gdsc = pm_domain::of_get(&usb, 0).unwrap();
        assert!(gdsc.is_on() && gdsc.stays_on());
        gdsc.get().unwrap();
        gdsc.put();
        assert!(gdsc.is_on());
        assert_eq!(region.get(0xf004, 4) & 1, 0);
        let gcc = (*root.get_child_by_name(c"clock-controller@100000").unwrap()).clone();
        gdsc.get().unwrap();
        pm_domain::of_genpd_sync_state(&gcc);
        assert!(gdsc.is_on(), "it has a user");
        gdsc.put();
        assert!(!gdsc.is_on());
        assert_eq!(region.get(0xf004, 4) & 1, 1);
        gdsc.get().unwrap();
        assert!(gdsc.is_on());
        assert_eq!(region.get(0xf004, 4) & 1, 0);
        assert_eq!(region.get(0xf008, 4), 1 << 16);

        // The block reset of the USB controller.
        let rst = ResetControl::of_get(&usb, None).unwrap();
        rst.assert().unwrap();
        assert_eq!(region.get(0xf000, 4) & 1, 1);
        rst.deassert().unwrap();
        assert_eq!(region.get(0xf000, 4) & 1, 0);
    }
}
