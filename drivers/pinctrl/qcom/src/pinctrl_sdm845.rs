// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2019, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/pinctrl/qcom/pinctrl-sdm845.c
// (GPL-2.0), onto kestrel-rfl. The tables below are generated from it.

//! The SDM845's TLMM: 150 GPIOs in three tiles (north, south, east) of
//! one register range, the UFS reset pad and the SD card pads.

use kernel::device::Core;
use kernel::pinctrl::{PinDesc, PinFunction};
use kernel::prelude::*;
use kernel::{of, platform};

use crate::pinctrl_msm::{MsmPinctrlData, MsmPinctrlSocData, MsmPingroup, msm_pinctrl_probe};

const NORTH: u32 = 0x0050_0000;
const SOUTH: u32 = 0x0090_0000;
const EAST: u32 = 0x0010_0000;
const REG_SIZE: u32 = 0x1000;

/// A bit that does not exist (Linux's -1 in a 5-bit field).
const NONE: u8 = 31;

/// Linux's `PINGROUP`: GPIO `id` in tile `base`, its GPIO function and
/// ten others.
macro_rules! pingroup {
    ($id:literal, $base:ident, $($f:ident),*) => {
        MsmPingroup {
            name: concat!("gpio", stringify!($id)),
            pins: &[$id],
            funcs: &[mux::gpio, $(mux::$f),*],
            ctl_reg: $base + REG_SIZE * $id,
            io_reg: $base + 0x4 + REG_SIZE * $id,
            intr_cfg_reg: $base + 0x8 + REG_SIZE * $id,
            intr_status_reg: $base + 0xc + REG_SIZE * $id,
            intr_target_reg: 0,
            mux_bit: 2,
            pull_bit: 0,
            drv_bit: 6,
            i2c_pull_bit: 0,
            od_bit: 0,
            egpio_enable: 0,
            egpio_present: 0,
            oe_bit: 9,
            in_bit: 0,
            out_bit: 1,
            intr_enable_bit: 0,
            intr_status_bit: 0,
            intr_ack_high: false,
            intr_wakeup_present_bit: 0,
            intr_wakeup_enable_bit: 0,
            intr_target_bit: 5,
            intr_target_width: 0,
            intr_target_kpss_val: 3,
            intr_raw_status_bit: 4,
            intr_polarity_bit: 1,
            intr_detection_bit: 2,
            intr_detection_width: 2,
        }
    };
}

/// Linux's `SDC_QDSD_PINGROUP`: an SD card pad with bias and drive
/// strength only.
macro_rules! sdc_qdsd_pingroup {
    ($name:ident, $pin:literal, $ctl:literal, $pull:literal, $drv:literal) => {
        MsmPingroup {
            name: stringify!($name),
            pins: &[$pin],
            funcs: &[],
            ctl_reg: $ctl,
            io_reg: 0,
            intr_cfg_reg: 0,
            intr_status_reg: 0,
            intr_target_reg: 0,
            mux_bit: NONE,
            pull_bit: $pull,
            drv_bit: $drv,
            i2c_pull_bit: 0,
            od_bit: 0,
            egpio_enable: 0,
            egpio_present: 0,
            oe_bit: NONE,
            in_bit: NONE,
            out_bit: NONE,
            intr_enable_bit: NONE,
            intr_status_bit: NONE,
            intr_ack_high: false,
            intr_wakeup_present_bit: 0,
            intr_wakeup_enable_bit: 0,
            intr_target_bit: NONE,
            intr_target_width: 0,
            intr_target_kpss_val: 0,
            intr_raw_status_bit: NONE,
            intr_polarity_bit: NONE,
            intr_detection_bit: NONE,
            intr_detection_width: NONE,
        }
    };
}

/// Linux's `UFS_RESET`: the UFS reset pad, an output only.
macro_rules! ufs_reset {
    ($name:ident, $pin:literal, $offset:literal) => {
        MsmPingroup {
            name: stringify!($name),
            pins: &[$pin],
            funcs: &[],
            ctl_reg: $offset,
            io_reg: $offset + 0x4,
            intr_cfg_reg: 0,
            intr_status_reg: 0,
            intr_target_reg: 0,
            mux_bit: NONE,
            pull_bit: 3,
            drv_bit: 0,
            i2c_pull_bit: 0,
            od_bit: 0,
            egpio_enable: 0,
            egpio_present: 0,
            oe_bit: NONE,
            in_bit: NONE,
            out_bit: 0,
            intr_enable_bit: NONE,
            intr_status_bit: NONE,
            intr_ack_high: false,
            intr_wakeup_present_bit: 0,
            intr_wakeup_enable_bit: 0,
            intr_target_bit: NONE,
            intr_target_width: 0,
            intr_target_kpss_val: 0,
            intr_raw_status_bit: NONE,
            intr_polarity_bit: NONE,
            intr_detection_bit: NONE,
            intr_detection_width: NONE,
        }
    };
}

/// The functions, Linux's `enum sdm845_functions`: indices into
/// [`SDM845_FUNCTIONS`]; `NA` is no function.
#[allow(non_upper_case_globals)]
mod mux {
    pub const gpio: u16 = 0;
    pub const adsp_ext: u16 = 1;
    pub const agera_pll: u16 = 2;
    pub const atest_char: u16 = 3;
    pub const atest_tsens: u16 = 4;
    pub const atest_tsens2: u16 = 5;
    pub const atest_usb1: u16 = 6;
    pub const atest_usb10: u16 = 7;
    pub const atest_usb11: u16 = 8;
    pub const atest_usb12: u16 = 9;
    pub const atest_usb13: u16 = 10;
    pub const atest_usb2: u16 = 11;
    pub const atest_usb20: u16 = 12;
    pub const atest_usb21: u16 = 13;
    pub const atest_usb22: u16 = 14;
    pub const atest_usb23: u16 = 15;
    pub const audio_ref: u16 = 16;
    pub const btfm_slimbus: u16 = 17;
    pub const cam_mclk: u16 = 18;
    pub const cci_async: u16 = 19;
    pub const cci_i2c: u16 = 20;
    pub const cci_timer0: u16 = 21;
    pub const cci_timer1: u16 = 22;
    pub const cci_timer2: u16 = 23;
    pub const cci_timer3: u16 = 24;
    pub const cci_timer4: u16 = 25;
    pub const cri_trng: u16 = 26;
    pub const cri_trng0: u16 = 27;
    pub const cri_trng1: u16 = 28;
    pub const dbg_out: u16 = 29;
    pub const ddr_bist: u16 = 30;
    pub const ddr_pxi0: u16 = 31;
    pub const ddr_pxi1: u16 = 32;
    pub const ddr_pxi2: u16 = 33;
    pub const ddr_pxi3: u16 = 34;
    pub const edp_hot: u16 = 35;
    pub const edp_lcd: u16 = 36;
    pub const gcc_gp1: u16 = 37;
    pub const gcc_gp2: u16 = 38;
    pub const gcc_gp3: u16 = 39;
    pub const jitter_bist: u16 = 40;
    pub const ldo_en: u16 = 41;
    pub const ldo_update: u16 = 42;
    pub const lpass_slimbus: u16 = 43;
    pub const m_voc: u16 = 44;
    pub const mdp_vsync: u16 = 45;
    pub const mdp_vsync0: u16 = 46;
    pub const mdp_vsync1: u16 = 47;
    pub const mdp_vsync2: u16 = 48;
    pub const mdp_vsync3: u16 = 49;
    pub const mss_lte: u16 = 50;
    pub const nav_pps: u16 = 51;
    pub const pa_indicator: u16 = 52;
    pub const pci_e0: u16 = 53;
    pub const pci_e1: u16 = 54;
    pub const phase_flag: u16 = 55;
    pub const pll_bist: u16 = 56;
    pub const pll_bypassnl: u16 = 57;
    pub const pll_reset: u16 = 58;
    pub const pri_mi2s: u16 = 59;
    pub const pri_mi2s_ws: u16 = 60;
    pub const prng_rosc: u16 = 61;
    pub const qdss_cti: u16 = 62;
    pub const qdss: u16 = 63;
    pub const qlink_enable: u16 = 64;
    pub const qlink_request: u16 = 65;
    pub const qspi_clk: u16 = 66;
    pub const qspi_cs: u16 = 67;
    pub const qspi_data: u16 = 68;
    pub const qua_mi2s: u16 = 69;
    pub const qup0: u16 = 70;
    pub const qup1: u16 = 71;
    pub const qup10: u16 = 72;
    pub const qup11: u16 = 73;
    pub const qup12: u16 = 74;
    pub const qup13: u16 = 75;
    pub const qup14: u16 = 76;
    pub const qup15: u16 = 77;
    pub const qup2: u16 = 78;
    pub const qup3: u16 = 79;
    pub const qup4: u16 = 80;
    pub const qup5: u16 = 81;
    pub const qup6: u16 = 82;
    pub const qup7: u16 = 83;
    pub const qup8: u16 = 84;
    pub const qup9: u16 = 85;
    pub const qup_l4: u16 = 86;
    pub const qup_l5: u16 = 87;
    pub const qup_l6: u16 = 88;
    pub const sd_write: u16 = 89;
    pub const sdc4_clk: u16 = 90;
    pub const sdc4_cmd: u16 = 91;
    pub const sdc4_data: u16 = 92;
    pub const sec_mi2s: u16 = 93;
    pub const sp_cmu: u16 = 94;
    pub const spkr_i2s: u16 = 95;
    pub const ter_mi2s: u16 = 96;
    pub const tgu_ch0: u16 = 97;
    pub const tgu_ch1: u16 = 98;
    pub const tgu_ch2: u16 = 99;
    pub const tgu_ch3: u16 = 100;
    pub const tsense_pwm1: u16 = 101;
    pub const tsense_pwm2: u16 = 102;
    pub const tsif1_clk: u16 = 103;
    pub const tsif1_data: u16 = 104;
    pub const tsif1_en: u16 = 105;
    pub const tsif1_error: u16 = 106;
    pub const tsif1_sync: u16 = 107;
    pub const tsif2_clk: u16 = 108;
    pub const tsif2_data: u16 = 109;
    pub const tsif2_en: u16 = 110;
    pub const tsif2_error: u16 = 111;
    pub const tsif2_sync: u16 = 112;
    pub const uim1_clk: u16 = 113;
    pub const uim1_data: u16 = 114;
    pub const uim1_present: u16 = 115;
    pub const uim1_reset: u16 = 116;
    pub const uim2_clk: u16 = 117;
    pub const uim2_data: u16 = 118;
    pub const uim2_present: u16 = 119;
    pub const uim2_reset: u16 = 120;
    pub const uim_batt: u16 = 121;
    pub const usb_phy: u16 = 122;
    pub const vfr_1: u16 = 123;
    pub const vsense_trigger: u16 = 124;
    pub const wlan1_adc0: u16 = 125;
    pub const wlan1_adc1: u16 = 126;
    pub const wlan2_adc0: u16 = 127;
    pub const wlan2_adc1: u16 = 128;
    pub const NA: u16 = 129;
}

static SDM845_PINS: [PinDesc; 154] = [
    PinDesc {
        number: 0,
        name: "GPIO_0",
    },
    PinDesc {
        number: 1,
        name: "GPIO_1",
    },
    PinDesc {
        number: 2,
        name: "GPIO_2",
    },
    PinDesc {
        number: 3,
        name: "GPIO_3",
    },
    PinDesc {
        number: 4,
        name: "GPIO_4",
    },
    PinDesc {
        number: 5,
        name: "GPIO_5",
    },
    PinDesc {
        number: 6,
        name: "GPIO_6",
    },
    PinDesc {
        number: 7,
        name: "GPIO_7",
    },
    PinDesc {
        number: 8,
        name: "GPIO_8",
    },
    PinDesc {
        number: 9,
        name: "GPIO_9",
    },
    PinDesc {
        number: 10,
        name: "GPIO_10",
    },
    PinDesc {
        number: 11,
        name: "GPIO_11",
    },
    PinDesc {
        number: 12,
        name: "GPIO_12",
    },
    PinDesc {
        number: 13,
        name: "GPIO_13",
    },
    PinDesc {
        number: 14,
        name: "GPIO_14",
    },
    PinDesc {
        number: 15,
        name: "GPIO_15",
    },
    PinDesc {
        number: 16,
        name: "GPIO_16",
    },
    PinDesc {
        number: 17,
        name: "GPIO_17",
    },
    PinDesc {
        number: 18,
        name: "GPIO_18",
    },
    PinDesc {
        number: 19,
        name: "GPIO_19",
    },
    PinDesc {
        number: 20,
        name: "GPIO_20",
    },
    PinDesc {
        number: 21,
        name: "GPIO_21",
    },
    PinDesc {
        number: 22,
        name: "GPIO_22",
    },
    PinDesc {
        number: 23,
        name: "GPIO_23",
    },
    PinDesc {
        number: 24,
        name: "GPIO_24",
    },
    PinDesc {
        number: 25,
        name: "GPIO_25",
    },
    PinDesc {
        number: 26,
        name: "GPIO_26",
    },
    PinDesc {
        number: 27,
        name: "GPIO_27",
    },
    PinDesc {
        number: 28,
        name: "GPIO_28",
    },
    PinDesc {
        number: 29,
        name: "GPIO_29",
    },
    PinDesc {
        number: 30,
        name: "GPIO_30",
    },
    PinDesc {
        number: 31,
        name: "GPIO_31",
    },
    PinDesc {
        number: 32,
        name: "GPIO_32",
    },
    PinDesc {
        number: 33,
        name: "GPIO_33",
    },
    PinDesc {
        number: 34,
        name: "GPIO_34",
    },
    PinDesc {
        number: 35,
        name: "GPIO_35",
    },
    PinDesc {
        number: 36,
        name: "GPIO_36",
    },
    PinDesc {
        number: 37,
        name: "GPIO_37",
    },
    PinDesc {
        number: 38,
        name: "GPIO_38",
    },
    PinDesc {
        number: 39,
        name: "GPIO_39",
    },
    PinDesc {
        number: 40,
        name: "GPIO_40",
    },
    PinDesc {
        number: 41,
        name: "GPIO_41",
    },
    PinDesc {
        number: 42,
        name: "GPIO_42",
    },
    PinDesc {
        number: 43,
        name: "GPIO_43",
    },
    PinDesc {
        number: 44,
        name: "GPIO_44",
    },
    PinDesc {
        number: 45,
        name: "GPIO_45",
    },
    PinDesc {
        number: 46,
        name: "GPIO_46",
    },
    PinDesc {
        number: 47,
        name: "GPIO_47",
    },
    PinDesc {
        number: 48,
        name: "GPIO_48",
    },
    PinDesc {
        number: 49,
        name: "GPIO_49",
    },
    PinDesc {
        number: 50,
        name: "GPIO_50",
    },
    PinDesc {
        number: 51,
        name: "GPIO_51",
    },
    PinDesc {
        number: 52,
        name: "GPIO_52",
    },
    PinDesc {
        number: 53,
        name: "GPIO_53",
    },
    PinDesc {
        number: 54,
        name: "GPIO_54",
    },
    PinDesc {
        number: 55,
        name: "GPIO_55",
    },
    PinDesc {
        number: 56,
        name: "GPIO_56",
    },
    PinDesc {
        number: 57,
        name: "GPIO_57",
    },
    PinDesc {
        number: 58,
        name: "GPIO_58",
    },
    PinDesc {
        number: 59,
        name: "GPIO_59",
    },
    PinDesc {
        number: 60,
        name: "GPIO_60",
    },
    PinDesc {
        number: 61,
        name: "GPIO_61",
    },
    PinDesc {
        number: 62,
        name: "GPIO_62",
    },
    PinDesc {
        number: 63,
        name: "GPIO_63",
    },
    PinDesc {
        number: 64,
        name: "GPIO_64",
    },
    PinDesc {
        number: 65,
        name: "GPIO_65",
    },
    PinDesc {
        number: 66,
        name: "GPIO_66",
    },
    PinDesc {
        number: 67,
        name: "GPIO_67",
    },
    PinDesc {
        number: 68,
        name: "GPIO_68",
    },
    PinDesc {
        number: 69,
        name: "GPIO_69",
    },
    PinDesc {
        number: 70,
        name: "GPIO_70",
    },
    PinDesc {
        number: 71,
        name: "GPIO_71",
    },
    PinDesc {
        number: 72,
        name: "GPIO_72",
    },
    PinDesc {
        number: 73,
        name: "GPIO_73",
    },
    PinDesc {
        number: 74,
        name: "GPIO_74",
    },
    PinDesc {
        number: 75,
        name: "GPIO_75",
    },
    PinDesc {
        number: 76,
        name: "GPIO_76",
    },
    PinDesc {
        number: 77,
        name: "GPIO_77",
    },
    PinDesc {
        number: 78,
        name: "GPIO_78",
    },
    PinDesc {
        number: 79,
        name: "GPIO_79",
    },
    PinDesc {
        number: 80,
        name: "GPIO_80",
    },
    PinDesc {
        number: 81,
        name: "GPIO_81",
    },
    PinDesc {
        number: 82,
        name: "GPIO_82",
    },
    PinDesc {
        number: 83,
        name: "GPIO_83",
    },
    PinDesc {
        number: 84,
        name: "GPIO_84",
    },
    PinDesc {
        number: 85,
        name: "GPIO_85",
    },
    PinDesc {
        number: 86,
        name: "GPIO_86",
    },
    PinDesc {
        number: 87,
        name: "GPIO_87",
    },
    PinDesc {
        number: 88,
        name: "GPIO_88",
    },
    PinDesc {
        number: 89,
        name: "GPIO_89",
    },
    PinDesc {
        number: 90,
        name: "GPIO_90",
    },
    PinDesc {
        number: 91,
        name: "GPIO_91",
    },
    PinDesc {
        number: 92,
        name: "GPIO_92",
    },
    PinDesc {
        number: 93,
        name: "GPIO_93",
    },
    PinDesc {
        number: 94,
        name: "GPIO_94",
    },
    PinDesc {
        number: 95,
        name: "GPIO_95",
    },
    PinDesc {
        number: 96,
        name: "GPIO_96",
    },
    PinDesc {
        number: 97,
        name: "GPIO_97",
    },
    PinDesc {
        number: 98,
        name: "GPIO_98",
    },
    PinDesc {
        number: 99,
        name: "GPIO_99",
    },
    PinDesc {
        number: 100,
        name: "GPIO_100",
    },
    PinDesc {
        number: 101,
        name: "GPIO_101",
    },
    PinDesc {
        number: 102,
        name: "GPIO_102",
    },
    PinDesc {
        number: 103,
        name: "GPIO_103",
    },
    PinDesc {
        number: 104,
        name: "GPIO_104",
    },
    PinDesc {
        number: 105,
        name: "GPIO_105",
    },
    PinDesc {
        number: 106,
        name: "GPIO_106",
    },
    PinDesc {
        number: 107,
        name: "GPIO_107",
    },
    PinDesc {
        number: 108,
        name: "GPIO_108",
    },
    PinDesc {
        number: 109,
        name: "GPIO_109",
    },
    PinDesc {
        number: 110,
        name: "GPIO_110",
    },
    PinDesc {
        number: 111,
        name: "GPIO_111",
    },
    PinDesc {
        number: 112,
        name: "GPIO_112",
    },
    PinDesc {
        number: 113,
        name: "GPIO_113",
    },
    PinDesc {
        number: 114,
        name: "GPIO_114",
    },
    PinDesc {
        number: 115,
        name: "GPIO_115",
    },
    PinDesc {
        number: 116,
        name: "GPIO_116",
    },
    PinDesc {
        number: 117,
        name: "GPIO_117",
    },
    PinDesc {
        number: 118,
        name: "GPIO_118",
    },
    PinDesc {
        number: 119,
        name: "GPIO_119",
    },
    PinDesc {
        number: 120,
        name: "GPIO_120",
    },
    PinDesc {
        number: 121,
        name: "GPIO_121",
    },
    PinDesc {
        number: 122,
        name: "GPIO_122",
    },
    PinDesc {
        number: 123,
        name: "GPIO_123",
    },
    PinDesc {
        number: 124,
        name: "GPIO_124",
    },
    PinDesc {
        number: 125,
        name: "GPIO_125",
    },
    PinDesc {
        number: 126,
        name: "GPIO_126",
    },
    PinDesc {
        number: 127,
        name: "GPIO_127",
    },
    PinDesc {
        number: 128,
        name: "GPIO_128",
    },
    PinDesc {
        number: 129,
        name: "GPIO_129",
    },
    PinDesc {
        number: 130,
        name: "GPIO_130",
    },
    PinDesc {
        number: 131,
        name: "GPIO_131",
    },
    PinDesc {
        number: 132,
        name: "GPIO_132",
    },
    PinDesc {
        number: 133,
        name: "GPIO_133",
    },
    PinDesc {
        number: 134,
        name: "GPIO_134",
    },
    PinDesc {
        number: 135,
        name: "GPIO_135",
    },
    PinDesc {
        number: 136,
        name: "GPIO_136",
    },
    PinDesc {
        number: 137,
        name: "GPIO_137",
    },
    PinDesc {
        number: 138,
        name: "GPIO_138",
    },
    PinDesc {
        number: 139,
        name: "GPIO_139",
    },
    PinDesc {
        number: 140,
        name: "GPIO_140",
    },
    PinDesc {
        number: 141,
        name: "GPIO_141",
    },
    PinDesc {
        number: 142,
        name: "GPIO_142",
    },
    PinDesc {
        number: 143,
        name: "GPIO_143",
    },
    PinDesc {
        number: 144,
        name: "GPIO_144",
    },
    PinDesc {
        number: 145,
        name: "GPIO_145",
    },
    PinDesc {
        number: 146,
        name: "GPIO_146",
    },
    PinDesc {
        number: 147,
        name: "GPIO_147",
    },
    PinDesc {
        number: 148,
        name: "GPIO_148",
    },
    PinDesc {
        number: 149,
        name: "GPIO_149",
    },
    PinDesc {
        number: 150,
        name: "UFS_RESET",
    },
    PinDesc {
        number: 151,
        name: "SDC2_CLK",
    },
    PinDesc {
        number: 152,
        name: "SDC2_CMD",
    },
    PinDesc {
        number: 153,
        name: "SDC2_DATA",
    },
];

static SDM845_FUNCTIONS: [PinFunction; 129] = [
    PinFunction {
        name: "gpio",
        groups: &[
            "gpio0", "gpio1", "gpio2", "gpio3", "gpio4", "gpio5", "gpio6", "gpio7", "gpio8",
            "gpio9", "gpio10", "gpio11", "gpio12", "gpio13", "gpio14", "gpio15", "gpio16",
            "gpio17", "gpio18", "gpio19", "gpio20", "gpio21", "gpio22", "gpio23", "gpio24",
            "gpio25", "gpio26", "gpio27", "gpio28", "gpio29", "gpio30", "gpio31", "gpio32",
            "gpio33", "gpio34", "gpio35", "gpio36", "gpio37", "gpio38", "gpio39", "gpio40",
            "gpio41", "gpio42", "gpio43", "gpio44", "gpio45", "gpio46", "gpio47", "gpio48",
            "gpio49", "gpio50", "gpio51", "gpio52", "gpio53", "gpio54", "gpio55", "gpio56",
            "gpio57", "gpio58", "gpio59", "gpio60", "gpio61", "gpio62", "gpio63", "gpio64",
            "gpio65", "gpio66", "gpio67", "gpio68", "gpio69", "gpio70", "gpio71", "gpio72",
            "gpio73", "gpio74", "gpio75", "gpio76", "gpio77", "gpio78", "gpio79", "gpio80",
            "gpio81", "gpio82", "gpio83", "gpio84", "gpio85", "gpio86", "gpio87", "gpio88",
            "gpio89", "gpio90", "gpio91", "gpio92", "gpio93", "gpio94", "gpio95", "gpio96",
            "gpio97", "gpio98", "gpio99", "gpio100", "gpio101", "gpio102", "gpio103", "gpio104",
            "gpio105", "gpio106", "gpio107", "gpio108", "gpio109", "gpio110", "gpio111", "gpio112",
            "gpio113", "gpio114", "gpio115", "gpio116", "gpio117", "gpio118", "gpio119", "gpio120",
            "gpio121", "gpio122", "gpio123", "gpio124", "gpio125", "gpio126", "gpio127", "gpio128",
            "gpio129", "gpio130", "gpio131", "gpio132", "gpio133", "gpio134", "gpio135", "gpio136",
            "gpio137", "gpio138", "gpio139", "gpio140", "gpio141", "gpio142", "gpio143", "gpio144",
            "gpio145", "gpio146", "gpio147", "gpio148", "gpio149",
        ],
        is_gpio: true,
    },
    PinFunction {
        name: "adsp_ext",
        groups: &["gpio118"],
        is_gpio: false,
    },
    PinFunction {
        name: "agera_pll",
        groups: &["gpio37"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_char",
        groups: &["gpio117", "gpio118", "gpio119", "gpio120", "gpio121"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_tsens",
        groups: &["gpio36"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_tsens2",
        groups: &["gpio7"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb1",
        groups: &["gpio7"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb10",
        groups: &["gpio11"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb11",
        groups: &["gpio10"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb12",
        groups: &["gpio9"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb13",
        groups: &["gpio8"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb2",
        groups: &["gpio73"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb20",
        groups: &["gpio77"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb21",
        groups: &["gpio76"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb22",
        groups: &["gpio75"],
        is_gpio: false,
    },
    PinFunction {
        name: "atest_usb23",
        groups: &["gpio74"],
        is_gpio: false,
    },
    PinFunction {
        name: "audio_ref",
        groups: &["gpio69"],
        is_gpio: false,
    },
    PinFunction {
        name: "btfm_slimbus",
        groups: &["gpio73", "gpio74"],
        is_gpio: false,
    },
    PinFunction {
        name: "cam_mclk",
        groups: &["gpio13", "gpio14", "gpio15", "gpio16"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_async",
        groups: &["gpio24", "gpio25", "gpio26"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_i2c",
        groups: &["gpio17", "gpio18", "gpio19", "gpio20"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_timer0",
        groups: &["gpio21"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_timer1",
        groups: &["gpio22"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_timer2",
        groups: &["gpio23"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_timer3",
        groups: &["gpio24"],
        is_gpio: false,
    },
    PinFunction {
        name: "cci_timer4",
        groups: &["gpio25"],
        is_gpio: false,
    },
    PinFunction {
        name: "cri_trng",
        groups: &["gpio62"],
        is_gpio: false,
    },
    PinFunction {
        name: "cri_trng0",
        groups: &["gpio60"],
        is_gpio: false,
    },
    PinFunction {
        name: "cri_trng1",
        groups: &["gpio61"],
        is_gpio: false,
    },
    PinFunction {
        name: "dbg_out",
        groups: &["gpio11"],
        is_gpio: false,
    },
    PinFunction {
        name: "ddr_bist",
        groups: &["gpio7", "gpio8", "gpio9", "gpio10"],
        is_gpio: false,
    },
    PinFunction {
        name: "ddr_pxi0",
        groups: &["gpio6", "gpio7"],
        is_gpio: false,
    },
    PinFunction {
        name: "ddr_pxi1",
        groups: &["gpio8", "gpio9"],
        is_gpio: false,
    },
    PinFunction {
        name: "ddr_pxi2",
        groups: &["gpio10", "gpio11"],
        is_gpio: false,
    },
    PinFunction {
        name: "ddr_pxi3",
        groups: &["gpio12", "gpio13"],
        is_gpio: false,
    },
    PinFunction {
        name: "edp_hot",
        groups: &["gpio113"],
        is_gpio: false,
    },
    PinFunction {
        name: "edp_lcd",
        groups: &["gpio11"],
        is_gpio: false,
    },
    PinFunction {
        name: "gcc_gp1",
        groups: &["gpio57", "gpio78"],
        is_gpio: false,
    },
    PinFunction {
        name: "gcc_gp2",
        groups: &["gpio21", "gpio58"],
        is_gpio: false,
    },
    PinFunction {
        name: "gcc_gp3",
        groups: &["gpio22", "gpio59"],
        is_gpio: false,
    },
    PinFunction {
        name: "jitter_bist",
        groups: &["gpio35"],
        is_gpio: false,
    },
    PinFunction {
        name: "ldo_en",
        groups: &["gpio97"],
        is_gpio: false,
    },
    PinFunction {
        name: "ldo_update",
        groups: &["gpio98"],
        is_gpio: false,
    },
    PinFunction {
        name: "lpass_slimbus",
        groups: &["gpio39", "gpio70", "gpio71", "gpio72"],
        is_gpio: false,
    },
    PinFunction {
        name: "m_voc",
        groups: &["gpio12"],
        is_gpio: false,
    },
    PinFunction {
        name: "mdp_vsync",
        groups: &["gpio10", "gpio11", "gpio12", "gpio97", "gpio98"],
        is_gpio: false,
    },
    PinFunction {
        name: "mdp_vsync0",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "mdp_vsync1",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "mdp_vsync2",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "mdp_vsync3",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "mss_lte",
        groups: &["gpio144", "gpio145"],
        is_gpio: false,
    },
    PinFunction {
        name: "nav_pps",
        groups: &[
            "gpio114", "gpio114", "gpio115", "gpio115", "gpio128", "gpio128", "gpio129", "gpio129",
            "gpio143", "gpio143",
        ],
        is_gpio: false,
    },
    PinFunction {
        name: "pa_indicator",
        groups: &["gpio135"],
        is_gpio: false,
    },
    PinFunction {
        name: "pci_e0",
        groups: &["gpio35", "gpio36"],
        is_gpio: false,
    },
    PinFunction {
        name: "pci_e1",
        groups: &["gpio102", "gpio103"],
        is_gpio: false,
    },
    PinFunction {
        name: "phase_flag",
        groups: &[
            "gpio29", "gpio30", "gpio52", "gpio53", "gpio54", "gpio55", "gpio56", "gpio57",
            "gpio58", "gpio59", "gpio60", "gpio61", "gpio62", "gpio63", "gpio64", "gpio74",
            "gpio75", "gpio76", "gpio77", "gpio89", "gpio90", "gpio96", "gpio99", "gpio100",
            "gpio103", "gpio137", "gpio138", "gpio139", "gpio140", "gpio141", "gpio142", "gpio143",
        ],
        is_gpio: false,
    },
    PinFunction {
        name: "pll_bist",
        groups: &["gpio36"],
        is_gpio: false,
    },
    PinFunction {
        name: "pll_bypassnl",
        groups: &["gpio13"],
        is_gpio: false,
    },
    PinFunction {
        name: "pll_reset",
        groups: &["gpio14"],
        is_gpio: false,
    },
    PinFunction {
        name: "pri_mi2s",
        groups: &["gpio64", "gpio65", "gpio67", "gpio68"],
        is_gpio: false,
    },
    PinFunction {
        name: "pri_mi2s_ws",
        groups: &["gpio66"],
        is_gpio: false,
    },
    PinFunction {
        name: "prng_rosc",
        groups: &["gpio102"],
        is_gpio: false,
    },
    PinFunction {
        name: "qdss_cti",
        groups: &[
            "gpio4", "gpio5", "gpio51", "gpio52", "gpio62", "gpio63", "gpio90", "gpio91",
        ],
        is_gpio: false,
    },
    PinFunction {
        name: "qdss",
        groups: &[
            "gpio13", "gpio14", "gpio15", "gpio16", "gpio17", "gpio18", "gpio19", "gpio20",
            "gpio21", "gpio22", "gpio23", "gpio24", "gpio25", "gpio26", "gpio27", "gpio28",
            "gpio29", "gpio30", "gpio41", "gpio42", "gpio43", "gpio44", "gpio75", "gpio76",
            "gpio77", "gpio79", "gpio80", "gpio93", "gpio117", "gpio118", "gpio119", "gpio120",
            "gpio121", "gpio122", "gpio123", "gpio124",
        ],
        is_gpio: false,
    },
    PinFunction {
        name: "qlink_enable",
        groups: &["gpio131"],
        is_gpio: false,
    },
    PinFunction {
        name: "qlink_request",
        groups: &["gpio130"],
        is_gpio: false,
    },
    PinFunction {
        name: "qspi_clk",
        groups: &["gpio95"],
        is_gpio: false,
    },
    PinFunction {
        name: "qspi_cs",
        groups: &["gpio89", "gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "qspi_data",
        groups: &["gpio91", "gpio92", "gpio93", "gpio94"],
        is_gpio: false,
    },
    PinFunction {
        name: "qua_mi2s",
        groups: &[
            "gpio57", "gpio58", "gpio59", "gpio60", "gpio61", "gpio62", "gpio63",
        ],
        is_gpio: false,
    },
    PinFunction {
        name: "qup0",
        groups: &["gpio0", "gpio1", "gpio2", "gpio3"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup1",
        groups: &["gpio17", "gpio18", "gpio19", "gpio20"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup10",
        groups: &["gpio53", "gpio54", "gpio55", "gpio56"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup11",
        groups: &["gpio31", "gpio32", "gpio33", "gpio34"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup12",
        groups: &["gpio49", "gpio50", "gpio51", "gpio52"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup13",
        groups: &["gpio105", "gpio106", "gpio107", "gpio108"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup14",
        groups: &["gpio31", "gpio32", "gpio33", "gpio34"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup15",
        groups: &["gpio81", "gpio82", "gpio83", "gpio84"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup2",
        groups: &["gpio27", "gpio28", "gpio29", "gpio30"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup3",
        groups: &["gpio41", "gpio42", "gpio43", "gpio44"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup4",
        groups: &["gpio89", "gpio90", "gpio91", "gpio92"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup5",
        groups: &["gpio85", "gpio86", "gpio87", "gpio88"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup6",
        groups: &["gpio45", "gpio46", "gpio47", "gpio48"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup7",
        groups: &["gpio93", "gpio94", "gpio95", "gpio96"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup8",
        groups: &["gpio65", "gpio66", "gpio67", "gpio68"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup9",
        groups: &["gpio4", "gpio5", "gpio6", "gpio7"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup_l4",
        groups: &["gpio8", "gpio35", "gpio105", "gpio123"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup_l5",
        groups: &["gpio9", "gpio36", "gpio106", "gpio124"],
        is_gpio: false,
    },
    PinFunction {
        name: "qup_l6",
        groups: &["gpio10", "gpio37", "gpio107", "gpio125"],
        is_gpio: false,
    },
    PinFunction {
        name: "sd_write",
        groups: &["gpio40"],
        is_gpio: false,
    },
    PinFunction {
        name: "sdc4_clk",
        groups: &["gpio93"],
        is_gpio: false,
    },
    PinFunction {
        name: "sdc4_cmd",
        groups: &["gpio91"],
        is_gpio: false,
    },
    PinFunction {
        name: "sdc4_data",
        groups: &["gpio92", "gpio94", "gpio95", "gpio96"],
        is_gpio: false,
    },
    PinFunction {
        name: "sec_mi2s",
        groups: &["gpio79", "gpio80", "gpio81", "gpio82", "gpio83"],
        is_gpio: false,
    },
    PinFunction {
        name: "sp_cmu",
        groups: &["gpio64"],
        is_gpio: false,
    },
    PinFunction {
        name: "spkr_i2s",
        groups: &["gpio69", "gpio70", "gpio71", "gpio72"],
        is_gpio: false,
    },
    PinFunction {
        name: "ter_mi2s",
        groups: &["gpio74", "gpio75", "gpio76", "gpio77", "gpio78"],
        is_gpio: false,
    },
    PinFunction {
        name: "tgu_ch0",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "tgu_ch1",
        groups: &["gpio91"],
        is_gpio: false,
    },
    PinFunction {
        name: "tgu_ch2",
        groups: &["gpio92"],
        is_gpio: false,
    },
    PinFunction {
        name: "tgu_ch3",
        groups: &["gpio89"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsense_pwm1",
        groups: &["gpio71"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsense_pwm2",
        groups: &["gpio71"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif1_clk",
        groups: &["gpio89"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif1_data",
        groups: &["gpio91"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif1_en",
        groups: &["gpio90"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif1_error",
        groups: &["gpio40"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif1_sync",
        groups: &["gpio12"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif2_clk",
        groups: &["gpio93"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif2_data",
        groups: &["gpio95"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif2_en",
        groups: &["gpio94"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif2_error",
        groups: &["gpio92"],
        is_gpio: false,
    },
    PinFunction {
        name: "tsif2_sync",
        groups: &["gpio96"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim1_clk",
        groups: &["gpio110"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim1_data",
        groups: &["gpio109"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim1_present",
        groups: &["gpio112"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim1_reset",
        groups: &["gpio111"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim2_clk",
        groups: &["gpio106"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim2_data",
        groups: &["gpio105"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim2_present",
        groups: &["gpio108"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim2_reset",
        groups: &["gpio107"],
        is_gpio: false,
    },
    PinFunction {
        name: "uim_batt",
        groups: &["gpio113"],
        is_gpio: false,
    },
    PinFunction {
        name: "usb_phy",
        groups: &["gpio38"],
        is_gpio: false,
    },
    PinFunction {
        name: "vfr_1",
        groups: &["gpio92"],
        is_gpio: false,
    },
    PinFunction {
        name: "vsense_trigger",
        groups: &["gpio7"],
        is_gpio: false,
    },
    PinFunction {
        name: "wlan1_adc0",
        groups: &["gpio9"],
        is_gpio: false,
    },
    PinFunction {
        name: "wlan1_adc1",
        groups: &["gpio8"],
        is_gpio: false,
    },
    PinFunction {
        name: "wlan2_adc0",
        groups: &["gpio11"],
        is_gpio: false,
    },
    PinFunction {
        name: "wlan2_adc1",
        groups: &["gpio10"],
        is_gpio: false,
    },
];

static SDM845_GROUPS: [MsmPingroup; 154] = [
    pingroup!(0, EAST, qup0, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(1, EAST, qup0, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(2, EAST, qup0, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(3, EAST, qup0, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(4, NORTH, qup9, qdss_cti, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(5, NORTH, qup9, qdss_cti, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(6, NORTH, qup9, NA, ddr_pxi0, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        7,
        NORTH,
        qup9,
        ddr_bist,
        NA,
        atest_tsens2,
        vsense_trigger,
        atest_usb1,
        ddr_pxi0,
        NA,
        NA,
        NA
    ),
    pingroup!(
        8,
        EAST,
        qup_l4,
        NA,
        ddr_bist,
        NA,
        NA,
        wlan1_adc1,
        atest_usb13,
        ddr_pxi1,
        NA,
        NA
    ),
    pingroup!(
        9,
        EAST,
        qup_l5,
        ddr_bist,
        NA,
        wlan1_adc0,
        atest_usb12,
        ddr_pxi1,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        10,
        EAST,
        mdp_vsync,
        qup_l6,
        ddr_bist,
        wlan2_adc1,
        atest_usb11,
        ddr_pxi2,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        11,
        EAST,
        mdp_vsync,
        edp_lcd,
        dbg_out,
        wlan2_adc0,
        atest_usb10,
        ddr_pxi2,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        12, SOUTH, mdp_vsync, m_voc, tsif1_sync, ddr_pxi3, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        13,
        SOUTH,
        cam_mclk,
        pll_bypassnl,
        qdss,
        ddr_pxi3,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        14, SOUTH, cam_mclk, pll_reset, qdss, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(15, SOUTH, cam_mclk, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(16, SOUTH, cam_mclk, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(17, SOUTH, cci_i2c, qup1, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(18, SOUTH, cci_i2c, qup1, NA, qdss, NA, NA, NA, NA, NA, NA),
    pingroup!(19, SOUTH, cci_i2c, qup1, NA, qdss, NA, NA, NA, NA, NA, NA),
    pingroup!(20, SOUTH, cci_i2c, qup1, NA, qdss, NA, NA, NA, NA, NA, NA),
    pingroup!(
        21, SOUTH, cci_timer0, gcc_gp2, qdss, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        22, SOUTH, cci_timer1, gcc_gp3, qdss, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(23, SOUTH, cci_timer2, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        24, SOUTH, cci_timer3, cci_async, qdss, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        25, SOUTH, cci_timer4, cci_async, qdss, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(26, SOUTH, cci_async, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(27, EAST, qup2, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(28, EAST, qup2, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(29, EAST, qup2, NA, phase_flag, qdss, NA, NA, NA, NA, NA, NA),
    pingroup!(30, EAST, qup2, phase_flag, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(31, NORTH, qup11, qup14, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(32, NORTH, qup11, qup14, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(33, NORTH, qup11, qup14, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(34, NORTH, qup11, qup14, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        35,
        SOUTH,
        pci_e0,
        qup_l4,
        jitter_bist,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        36,
        SOUTH,
        pci_e0,
        qup_l5,
        pll_bist,
        NA,
        atest_tsens,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(37, SOUTH, qup_l6, agera_pll, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(38, NORTH, usb_phy, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(39, EAST, lpass_slimbus, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        40,
        SOUTH,
        sd_write,
        tsif1_error,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(41, EAST, qup3, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(42, EAST, qup3, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(43, EAST, qup3, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(44, EAST, qup3, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(45, EAST, qup6, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(46, EAST, qup6, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(47, EAST, qup6, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(48, EAST, qup6, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(49, NORTH, qup12, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(50, NORTH, qup12, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(51, NORTH, qup12, qdss_cti, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        52, NORTH, qup12, phase_flag, qdss_cti, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(53, NORTH, qup10, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(54, NORTH, qup10, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(55, NORTH, qup10, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(56, NORTH, qup10, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        57, NORTH, qua_mi2s, gcc_gp1, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        58, NORTH, qua_mi2s, gcc_gp2, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        59, NORTH, qua_mi2s, gcc_gp3, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        60, NORTH, qua_mi2s, cri_trng0, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        61, NORTH, qua_mi2s, cri_trng1, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        62, NORTH, qua_mi2s, cri_trng, phase_flag, qdss_cti, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        63, NORTH, qua_mi2s, NA, phase_flag, qdss_cti, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        64, NORTH, pri_mi2s, sp_cmu, phase_flag, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(65, NORTH, pri_mi2s, qup8, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(66, NORTH, pri_mi2s_ws, qup8, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(67, NORTH, pri_mi2s, qup8, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(68, NORTH, pri_mi2s, qup8, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        69, EAST, spkr_i2s, audio_ref, NA, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        70,
        EAST,
        lpass_slimbus,
        spkr_i2s,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        71,
        EAST,
        lpass_slimbus,
        spkr_i2s,
        tsense_pwm1,
        tsense_pwm2,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        72,
        EAST,
        lpass_slimbus,
        spkr_i2s,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        73,
        EAST,
        btfm_slimbus,
        atest_usb2,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        74,
        EAST,
        btfm_slimbus,
        ter_mi2s,
        phase_flag,
        atest_usb23,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        75,
        EAST,
        ter_mi2s,
        phase_flag,
        qdss,
        atest_usb22,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        76,
        EAST,
        ter_mi2s,
        phase_flag,
        qdss,
        atest_usb21,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        77,
        EAST,
        ter_mi2s,
        phase_flag,
        qdss,
        atest_usb20,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(78, EAST, ter_mi2s, gcc_gp1, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(79, NORTH, sec_mi2s, NA, NA, qdss, NA, NA, NA, NA, NA, NA),
    pingroup!(80, NORTH, sec_mi2s, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(81, NORTH, sec_mi2s, qup15, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(82, NORTH, sec_mi2s, qup15, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(83, NORTH, sec_mi2s, qup15, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(84, NORTH, qup15, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(85, EAST, qup5, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(86, EAST, qup5, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(87, EAST, qup5, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(88, EAST, qup5, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        89, SOUTH, tsif1_clk, qup4, qspi_cs, tgu_ch3, phase_flag, NA, NA, NA, NA, NA
    ),
    pingroup!(
        90, SOUTH, tsif1_en, mdp_vsync0, qup4, qspi_cs, mdp_vsync1, mdp_vsync2, mdp_vsync3,
        tgu_ch0, phase_flag, qdss_cti
    ),
    pingroup!(
        91, SOUTH, tsif1_data, sdc4_cmd, qup4, qspi_data, tgu_ch1, NA, qdss_cti, NA, NA, NA
    ),
    pingroup!(
        92,
        SOUTH,
        tsif2_error,
        sdc4_data,
        qup4,
        qspi_data,
        vfr_1,
        tgu_ch2,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(
        93, SOUTH, tsif2_clk, sdc4_clk, qup7, qspi_data, NA, qdss, NA, NA, NA, NA
    ),
    pingroup!(
        94, SOUTH, tsif2_en, sdc4_data, qup7, qspi_data, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        95, SOUTH, tsif2_data, sdc4_data, qup7, qspi_clk, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        96, SOUTH, tsif2_sync, sdc4_data, qup7, phase_flag, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(97, NORTH, NA, NA, mdp_vsync, ldo_en, NA, NA, NA, NA, NA, NA),
    pingroup!(
        98, NORTH, NA, mdp_vsync, ldo_update, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(99, NORTH, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(100, NORTH, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(101, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        102, NORTH, pci_e1, prng_rosc, NA, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        103, NORTH, pci_e1, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(104, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        105, NORTH, uim2_data, qup13, qup_l4, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        106, NORTH, uim2_clk, qup13, qup_l5, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        107, NORTH, uim2_reset, qup13, qup_l6, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(
        108,
        NORTH,
        uim2_present,
        qup13,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(109, NORTH, uim1_data, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(110, NORTH, uim1_clk, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(111, NORTH, uim1_reset, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(112, NORTH, uim1_present, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        113, NORTH, uim_batt, edp_hot, NA, NA, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(114, NORTH, NA, nav_pps, nav_pps, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(115, NORTH, NA, nav_pps, nav_pps, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(116, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(117, NORTH, NA, qdss, atest_char, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        118, NORTH, adsp_ext, NA, qdss, atest_char, NA, NA, NA, NA, NA, NA
    ),
    pingroup!(119, NORTH, NA, qdss, atest_char, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(120, NORTH, NA, qdss, atest_char, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(121, NORTH, NA, qdss, atest_char, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(122, EAST, NA, qdss, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(123, EAST, qup_l4, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(124, EAST, qup_l5, NA, qdss, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(125, EAST, qup_l6, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(126, EAST, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(127, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(128, NORTH, nav_pps, nav_pps, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(129, NORTH, nav_pps, nav_pps, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        130,
        NORTH,
        qlink_request,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA,
        NA
    ),
    pingroup!(131, NORTH, qlink_enable, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(132, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(133, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(134, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(135, NORTH, NA, pa_indicator, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(136, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(137, NORTH, NA, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(138, NORTH, NA, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(139, NORTH, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(140, NORTH, NA, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(141, NORTH, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(142, NORTH, NA, phase_flag, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(
        143, NORTH, NA, nav_pps, nav_pps, NA, phase_flag, NA, NA, NA, NA, NA
    ),
    pingroup!(144, NORTH, mss_lte, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(145, NORTH, mss_lte, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(146, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(147, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(148, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    pingroup!(149, NORTH, NA, NA, NA, NA, NA, NA, NA, NA, NA, NA),
    ufs_reset!(ufs_reset, 150, 0x99f000),
    sdc_qdsd_pingroup!(sdc2_clk, 151, 0x99a000, 14, 6),
    sdc_qdsd_pingroup!(sdc2_cmd, 152, 0x99a000, 11, 3),
    sdc_qdsd_pingroup!(sdc2_data, 153, 0x99a000, 9, 0),
];

/// GPIOs that can wake the system through the PDC, and their PDC pins,
/// Linux's `sdm845_pdc_map`. Unused while the PDC is not driven.
#[allow(dead_code)]
static SDM845_PDC_MAP: [(u32, u32); 75] = [
    (1, 30),
    (3, 31),
    (5, 32),
    (10, 33),
    (11, 34),
    (20, 35),
    (22, 36),
    (24, 37),
    (26, 38),
    (30, 39),
    (31, 117),
    (32, 41),
    (34, 42),
    (36, 43),
    (37, 44),
    (38, 45),
    (39, 46),
    (40, 47),
    (41, 115),
    (43, 49),
    (44, 50),
    (46, 51),
    (48, 52),
    (49, 118),
    (52, 54),
    (53, 55),
    (54, 56),
    (56, 57),
    (57, 58),
    (58, 59),
    (59, 60),
    (60, 61),
    (61, 62),
    (62, 63),
    (63, 64),
    (64, 65),
    (66, 66),
    (68, 67),
    (71, 68),
    (73, 69),
    (77, 70),
    (78, 71),
    (79, 72),
    (80, 73),
    (84, 74),
    (85, 75),
    (86, 76),
    (88, 77),
    (89, 116),
    (91, 79),
    (92, 80),
    (95, 81),
    (96, 82),
    (97, 83),
    (101, 84),
    (103, 85),
    (104, 86),
    (115, 90),
    (116, 91),
    (117, 92),
    (118, 93),
    (119, 94),
    (120, 95),
    (121, 96),
    (122, 97),
    (123, 98),
    (124, 99),
    (125, 100),
    (127, 102),
    (128, 103),
    (129, 104),
    (130, 105),
    (132, 106),
    (133, 107),
    (145, 108),
];

static SDM845_PINCTRL: MsmPinctrlSocData = MsmPinctrlSocData {
    pins: &SDM845_PINS,
    functions: &SDM845_FUNCTIONS,
    groups: &SDM845_GROUPS,
    ngpios: 151,
    pull_no_keeper: false,
    reserved_gpios: &[],
    gpio_func: 0,
    egpio_func: 0,
};

struct Sdm845PinctrlDriver;

kernel::of_device_table!(
    SDM845_PINCTRL_OF_MATCH,
    (),
    [(of::DeviceId::new(c"qcom,sdm845-pinctrl"), ())]
);

impl platform::Driver for Sdm845PinctrlDriver {
    type IdInfo = ();
    type Data<'bound> = MsmPinctrlData<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&SDM845_PINCTRL_OF_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<MsmPinctrlData<'bound>, Error> + 'bound {
        msm_pinctrl_probe(pdev, &SDM845_PINCTRL)
    }
}

kernel::module_platform_driver! {
    type: Sdm845PinctrlDriver,
    name: "sdm845-pinctrl",
    authors: ["The Linux Foundation"],
    description: "QTI sdm845 pinctrl driver",
    license: "GPL v2",
}
