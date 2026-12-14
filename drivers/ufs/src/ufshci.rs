// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2011-2013 Samsung India Software Operations
// Copyright (c) 2013-2016, The Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's include/ufs/ufshci.h and
// include/ufs/ufs.h (by Santosh Yaraganavi, Vinayak Holikatti and
// others), which are GPL-2.0-or-later; this translation uses them under
// version 2, as the rest of the tree is. Only what the drivers here use.

//! The UFS host controller interface (UFSHCI): registers, descriptors
//! and UPIU layouts.

/// Registers.
pub const REG_CONTROLLER_CAPABILITIES: usize = 0x00;
pub const REG_UFS_VERSION: usize = 0x08;
pub const REG_CONTROLLER_PID: usize = 0x10;
pub const REG_CONTROLLER_MID: usize = 0x14;
pub const REG_INTERRUPT_STATUS: usize = 0x20;
pub const REG_INTERRUPT_ENABLE: usize = 0x24;
pub const REG_CONTROLLER_STATUS: usize = 0x30;
pub const REG_CONTROLLER_ENABLE: usize = 0x34;
pub const REG_UIC_ERROR_CODE_PHY_ADAPTER_LAYER: usize = 0x38;
pub const REG_UIC_ERROR_CODE_DATA_LINK_LAYER: usize = 0x3c;
pub const REG_UIC_ERROR_CODE_NETWORK_LAYER: usize = 0x40;
pub const REG_UIC_ERROR_CODE_TRANSPORT_LAYER: usize = 0x44;
pub const REG_UIC_ERROR_CODE_DME: usize = 0x48;
/// In each UIC error code register: the layer reported an error.
pub const UIC_LAYER_ERROR: u32 = 0x8000_0000;
pub const REG_UTP_TRANSFER_REQ_INT_AGG_CONTROL: usize = 0x4c;
pub const REG_UTP_TRANSFER_REQ_LIST_BASE_L: usize = 0x50;
pub const REG_UTP_TRANSFER_REQ_LIST_BASE_H: usize = 0x54;
pub const REG_UTP_TRANSFER_REQ_DOOR_BELL: usize = 0x58;
pub const REG_UTP_TRANSFER_REQ_LIST_CLEAR: usize = 0x5c;
pub const REG_UTP_TRANSFER_REQ_LIST_RUN_STOP: usize = 0x60;
pub const REG_UTP_TASK_REQ_LIST_BASE_L: usize = 0x70;
pub const REG_UTP_TASK_REQ_LIST_BASE_H: usize = 0x74;
pub const REG_UTP_TASK_REQ_DOOR_BELL: usize = 0x78;
pub const REG_UTP_TASK_REQ_LIST_CLEAR: usize = 0x7c;
pub const REG_UTP_TASK_REQ_LIST_RUN_STOP: usize = 0x80;
pub const REG_UIC_COMMAND: usize = 0x90;
pub const REG_UIC_COMMAND_ARG_1: usize = 0x94;
pub const REG_UIC_COMMAND_ARG_2: usize = 0x98;
pub const REG_UIC_COMMAND_ARG_3: usize = 0x9c;
/// The size of the standard register space.
pub const UFSHCI_REG_SPACE_SIZE: usize = 0xa0;

/// Controller capabilities.
pub const MASK_TRANSFER_REQUESTS_SLOTS_SDB: u32 = 0x0000_001f;
pub const MASK_TASK_MANAGEMENT_REQUEST_SLOTS: u32 = 0x0007_0000;
pub const MASK_64_ADDRESSING_SUPPORT: u32 = 0x0100_0000;

/// Interrupt status (and enable) bits.
pub const UTP_TRANSFER_REQ_COMPL: u32 = 0x1;
pub const UIC_ERROR: u32 = 0x4;
pub const UIC_LINK_LOST: u32 = 0x80;
pub const UTP_TASK_REQ_COMPL: u32 = 0x200;
pub const UIC_COMMAND_COMPL: u32 = 0x400;
pub const DEVICE_FATAL_ERROR: u32 = 0x800;
pub const UTP_ERROR: u32 = 0x1000;
pub const CONTROLLER_FATAL_ERROR: u32 = 0x10000;
pub const SYSTEM_BUS_FATAL_ERROR: u32 = 0x20000;
pub const CRYPTO_ENGINE_FATAL_ERROR: u32 = 0x40000;
pub const INT_FATAL_ERRORS: u32 = DEVICE_FATAL_ERROR
    | CONTROLLER_FATAL_ERROR
    | SYSTEM_BUS_FATAL_ERROR
    | CRYPTO_ENGINE_FATAL_ERROR
    | UIC_LINK_LOST
    | UTP_ERROR;
pub const UFSHCD_ERROR_MASK: u32 = UIC_ERROR | INT_FATAL_ERRORS;

/// Controller status bits.
pub const DEVICE_PRESENT: u32 = 0x1;
pub const UTP_TRANSFER_REQ_LIST_READY: u32 = 0x2;
pub const UTP_TASK_REQ_LIST_READY: u32 = 0x4;
pub const UIC_COMMAND_READY: u32 = 0x8;
pub const UFSHCD_STATUS_READY: u32 =
    UTP_TRANSFER_REQ_LIST_READY | UTP_TASK_REQ_LIST_READY | UIC_COMMAND_READY;
pub const UIC_POWER_MODE_CHANGE_REQ_STATUS_MASK: u32 = 0x7 << 8;
/// Interrupt status: a power mode change finished (UPMS).
pub const UIC_POWER_MODE: u32 = 0x10;
/// The power mode change request status (UPMCRS) of a change that
/// worked.
pub const PWR_LOCAL: u32 = 0x01;

pub const CONTROLLER_ENABLE: u32 = 0x1;
pub const CONTROLLER_DISABLE: u32 = 0x0;
pub const UTP_TRANSFER_REQ_LIST_RUN_STOP_BIT: u32 = 0x1;
pub const UTP_TASK_REQ_LIST_RUN_STOP_BIT: u32 = 0x1;

/// UIC commands.
pub const UIC_CMD_DME_GET: u32 = 0x01;
pub const UIC_CMD_DME_SET: u32 = 0x02;
pub const UIC_CMD_DME_PEER_GET: u32 = 0x03;
pub const UIC_CMD_DME_PEER_SET: u32 = 0x04;
pub const UIC_CMD_DME_LINK_STARTUP: u32 = 0x16;
pub const MASK_UIC_COMMAND_RESULT: u32 = 0xff;
pub const UIC_CMD_RESULT_SUCCESS: u32 = 0x00;

/// The selector argument of DME_GET and DME_SET for attribute `attr`.
pub const fn uic_arg_mib(attr: u32) -> u32 {
    (attr & 0xffff) << 16
}

/// The same for attribute `attr` of lane `sel` (`UIC_ARG_MIB_SEL`).
pub const fn uic_arg_mib_sel(attr: u32, sel: u32) -> u32 {
    (attr & 0xffff) << 16 | (sel & 0xffff)
}

/// `UIC_ARG_MPHY_TX_GEN_SEL_INDEX`: the selector of transmit lane `lane`.
pub const fn uic_arg_mphy_tx_gen_sel_index(lane: u32) -> u32 {
    lane
}

/// UniPro attributes read after link startup.
pub const PA_CONNECTEDTXDATALANES: u32 = 0x1561;
pub const PA_CONNECTEDRXDATALANES: u32 = 0x1581;
pub const PA_PWRMODE: u32 = 0x1571;
pub const PA_RXGEAR: u32 = 0x1583;
pub const PA_TXGEAR: u32 = 0x1568;

/// UniPro attributes of a power mode change (`unipro.h`).
pub const PA_ACTIVETXDATALANES: u32 = 0x1560;
pub const PA_TXTERMINATION: u32 = 0x1569;
pub const PA_HSSERIES: u32 = 0x156a;
pub const PA_ACTIVERXDATALANES: u32 = 0x1580;
pub const PA_RXTERMINATION: u32 = 0x1584;
pub const PA_MAXRXPWMGEAR: u32 = 0x1586;
pub const PA_MAXRXHSGEAR: u32 = 0x1587;
pub const PA_HIBERN8TIME: u32 = 0x15a7;
pub const PA_TACTIVATE: u32 = 0x15a8;
pub const PA_GRANULARITY: u32 = 0x15aa;
pub const PA_PWRMODEUSERDATA0: u32 = 0x15b0;
pub const PA_PWRMODEUSERDATA1: u32 = 0x15b1;
pub const PA_PWRMODEUSERDATA2: u32 = 0x15b2;
pub const PA_PWRMODEUSERDATA3: u32 = 0x15b3;
pub const PA_PWRMODEUSERDATA4: u32 = 0x15b4;
pub const PA_PWRMODEUSERDATA5: u32 = 0x15b5;
pub const DME_LOCAL_FC0_PROTECTION_TIMEOUT_VAL: u32 = 0xd041;
pub const DME_LOCAL_TC0_REPLAY_TIMEOUT_VAL: u32 = 0xd042;
pub const DME_LOCAL_AFC0_REQ_TIMEOUT_VAL: u32 = 0xd043;
/// The data link layer's default timeouts.
pub const DL_FC0_PROTECTION_TIMEOUT_VAL_DEFAULT: u32 = 8191;
pub const DL_TC0_REPLAY_TIMEOUT_VAL_DEFAULT: u32 = 65535;
pub const DL_AFC0_REQ_TIMEOUT_VAL_DEFAULT: u32 = 32767;
pub const DL_FC1_PROTECTION_TIMEOUT_VAL_DEFAULT: u32 = 8191;
pub const DL_TC1_REPLAY_TIMEOUT_VAL_DEFAULT: u32 = 65535;
pub const DL_AFC1_REQ_TIMEOUT_VAL_DEFAULT: u32 = 32767;
pub const PA_GRANULARITY_MIN_VAL: u32 = 1;
pub const PA_GRANULARITY_MAX_VAL: u32 = 6;

/// Power modes (`PA_PWRMODE` holds rx << 4 | tx).
pub const FAST_MODE: u32 = 1;
pub const SLOW_MODE: u32 = 2;
pub const FASTAUTO_MODE: u32 = 4;
pub const SLOWAUTO_MODE: u32 = 5;
/// HS series.
pub const PA_HS_MODE_A: u32 = 1;
pub const PA_HS_MODE_B: u32 = 2;
pub const UFS_PWM_G1: u32 = 1;
pub const UFS_PWM_G4: u32 = 4;
pub const UFS_HS_G2: u32 = 2;
pub const UFS_HS_G3: u32 = 3;
pub const UFS_LANE_1: u32 = 1;
pub const UFS_LANE_2: u32 = 2;
pub const UFS_MAX_LANES: u32 = 2;

/// M-PHY: whether a transmit lane may use line control commands.
pub const TX_LCC_ENABLE: u32 = 0x002c;

/// A transfer request descriptor (`struct utp_transfer_req_desc`): 32
/// bytes, little-endian.
pub const UTRD_SIZE: usize = 32;
/// Byte 3 of its header: interrupt (bit 0), data direction (bits 1-2),
/// command type (bits 4-7).
pub const UTRD_FLAGS: usize = 3;
/// Byte 8: overall command status.
pub const UTRD_OCS: usize = 8;
pub const UTRD_UCD_BASE: usize = 16;
pub const UTRD_RESPONSE_LENGTH: usize = 24;
pub const UTRD_RESPONSE_OFFSET: usize = 26;
pub const UTRD_PRDT_LENGTH: usize = 28;
pub const UTRD_PRDT_OFFSET: usize = 30;

pub const UTP_CMD_TYPE_UFS_STORAGE: u8 = 0x1;
pub const UTP_NO_DATA_TRANSFER: u8 = 0;
pub const UTP_HOST_TO_DEVICE: u8 = 1;
pub const UTP_DEVICE_TO_HOST: u8 = 2;

/// Overall command status.
pub const OCS_SUCCESS: u8 = 0x0;
pub const OCS_ABORTED: u8 = 0x6;
pub const OCS_INVALID_COMMAND_STATUS: u8 = 0x0f;
pub const MASK_OCS: u8 = 0x0f;

/// A command descriptor: the request UPIU, the response UPIU, then the
/// PRD table (`struct utp_transfer_cmd_desc`).
pub const ALIGNED_UPIU_SIZE: usize = 512;
/// A PRD table entry (`struct ufshcd_sg_entry`): address, reserved, size
/// less one.
pub const PRDT_ENTRY_SIZE: usize = 16;
pub const PRDT_DATA_BYTE_COUNT_MAX: usize = 256 * 1024;

/// UPIU transaction codes.
pub const UPIU_TRANSACTION_NOP_OUT: u8 = 0x00;
pub const UPIU_TRANSACTION_COMMAND: u8 = 0x01;
pub const UPIU_TRANSACTION_TASK_REQ: u8 = 0x04;
pub const UPIU_TRANSACTION_QUERY_REQ: u8 = 0x16;
pub const UPIU_TRANSACTION_NOP_IN: u8 = 0x20;
pub const UPIU_TRANSACTION_RESPONSE: u8 = 0x21;
pub const UPIU_TRANSACTION_TASK_RSP: u8 = 0x24;
pub const UPIU_TRANSACTION_QUERY_RSP: u8 = 0x36;
pub const UPIU_TRANSACTION_REJECT_UPIU: u8 = 0x3f;

/// UPIU command flags.
pub const UPIU_CMD_FLAGS_NONE: u8 = 0x00;
pub const UPIU_CMD_FLAGS_WRITE: u8 = 0x20;
pub const UPIU_CMD_FLAGS_READ: u8 = 0x40;

/// Offsets in a UPIU (`struct utp_upiu_header`, big-endian fields).
pub const UPIU_TRANSACTION_CODE: usize = 0;
pub const UPIU_FLAGS: usize = 1;
pub const UPIU_LUN: usize = 2;
pub const UPIU_TASK_TAG: usize = 3;
pub const UPIU_QUERY_FUNCTION: usize = 5;
pub const UPIU_RESPONSE: usize = 6;
pub const UPIU_STATUS: usize = 7;
/// Command UPIU: expected data transfer length, then the CDB.
pub const UPIU_EXP_DATA_TRANSFER_LEN: usize = 12;
pub const UPIU_CDB: usize = 16;
pub const UFS_CDB_SIZE: usize = 16;
/// Response UPIU: residual count, sense length and sense data.
pub const UPIU_RESIDUAL_TRANSFER_COUNT: usize = 12;
pub const UPIU_SENSE_DATA_LEN: usize = 32;
pub const UPIU_SENSE_DATA: usize = 34;
pub const UFS_SENSE_SIZE: usize = 18;
/// Query UPIU: opcode, idn, index, selector, ..., value.
pub const UPIU_QUERY_OPCODE: usize = 12;
pub const UPIU_QUERY_IDN: usize = 13;
pub const UPIU_QUERY_INDEX: usize = 14;
pub const UPIU_QUERY_SELECTOR: usize = 15;
pub const UPIU_QUERY_VALUE: usize = 20;
/// How much of a request or response UPIU is cleared before use
/// (`struct utp_upiu_req`, `struct utp_upiu_rsp`).
pub const UPIU_SIZE: usize = 64;

pub const UPIU_QUERY_FUNC_STANDARD_READ_REQUEST: u8 = 0x01;
pub const UPIU_QUERY_FUNC_STANDARD_WRITE_REQUEST: u8 = 0x81;

/// Query opcodes.
pub const UPIU_QUERY_OPCODE_READ_DESC: u8 = 0x1;
pub const UPIU_QUERY_OPCODE_WRITE_DESC: u8 = 0x2;
pub const UPIU_QUERY_OPCODE_READ_ATTR: u8 = 0x3;
pub const UPIU_QUERY_OPCODE_WRITE_ATTR: u8 = 0x4;
pub const UPIU_QUERY_OPCODE_READ_FLAG: u8 = 0x5;
pub const UPIU_QUERY_OPCODE_SET_FLAG: u8 = 0x6;
pub const UPIU_QUERY_OPCODE_CLEAR_FLAG: u8 = 0x7;
pub const UPIU_QUERY_OPCODE_TOGGLE_FLAG: u8 = 0x8;

pub const QUERY_FLAG_IDN_FDEVICEINIT: u8 = 0x01;
pub const QUERY_ATTR_IDN_REF_CLK_FREQ: u8 = 0x0a;
pub const QUERY_DESC_IDN_DEVICE: u8 = 0x00;
/// The device descriptor's wManufacturerID (big-endian).
pub const DEVICE_DESC_PARAM_MANF_ID: usize = 0x18;
pub const QUERY_DESC_MAX_SIZE: usize = 255;
/// Query UPIU: the data segment's length (descriptors), and where the
/// data starts.
pub const UPIU_QUERY_LENGTH: usize = 18;
pub const UPIU_HEADER_SIZE: usize = 32;
pub const QUERY_RESULT_SUCCESS: u8 = 0x00;

/// LUNs: well-known LUs have bit 7 set in a UPIU, and are SCSI LUNs from
/// 0xc100 on (`SCSI_W_LUN_BASE`).
pub const UFS_UPIU_MAX_UNIT_NUM_ID: u64 = 0x7f;
pub const UFS_UPIU_WLUN_ID: u8 = 1 << 7;
pub const SCSI_W_LUN_BASE: u64 = 0xc100;
pub const UFS_MAX_LUNS: u64 = SCSI_W_LUN_BASE + UFS_UPIU_MAX_UNIT_NUM_ID;

/// Linux's `ufshcd_scsi_to_upiu_lun`.
pub const fn scsi_to_upiu_lun(lun: u64) -> u8 {
    if lun & 0xff00 == SCSI_W_LUN_BASE {
        (lun & UFS_UPIU_MAX_UNIT_NUM_ID) as u8 | UFS_UPIU_WLUN_ID
    } else {
        (lun & UFS_UPIU_MAX_UNIT_NUM_ID) as u8
    }
}

/// A task management request descriptor (`struct utp_task_req_desc`):
/// the header (interrupt bit and OCS as in a transfer request's), then
/// the request UPIU and room for the response UPIU.
pub const UTMRD_SIZE: usize = 80;
pub const UTMRD_REQUEST: usize = 16;
pub const UTMRD_RESPONSE: usize = 48;
/// In the request UPIU: the task management function (header byte 5),
/// then input parameters 1 (the LUN) and 2 (the task tag), big-endian.
pub const UPIU_TM_FUNCTION: usize = 5;
pub const UPIU_TM_INPUT_PARAM1: usize = 12;
pub const UPIU_TM_INPUT_PARAM2: usize = 16;
/// In the response UPIU: output parameter 1, whose low byte is the
/// service response.
pub const UPIU_TM_OUTPUT_PARAM1: usize = 12;

/// Task management functions.
pub const UFS_ABORT_TASK: u8 = 0x01;
pub const UFS_QUERY_TASK: u8 = 0x80;

/// Task management service responses.
pub const UPIU_TASK_MANAGEMENT_FUNC_COMPL: u8 = 0x00;
pub const UPIU_TASK_MANAGEMENT_FUNC_NOT_SUPPORTED: u8 = 0x04;
pub const UPIU_TASK_MANAGEMENT_FUNC_FAILED: u8 = 0x05;
pub const UPIU_TASK_MANAGEMENT_FUNC_SUCCEEDED: u8 = 0x08;
