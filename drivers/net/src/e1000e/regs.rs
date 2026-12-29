// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/{regs,defines,82571}.h
// (GPL-2.0-only), onto kestrel-rfl.

//! The registers of the 82571 family and the bits in them, by register.

/// Offsets (`regs.h`), of those the driver uses.
pub mod reg {
    pub const CTRL: usize = 0x00000;
    pub const STATUS: usize = 0x00008;
    pub const EECD: usize = 0x00010;
    pub const EERD: usize = 0x00014;
    pub const CTRL_EXT: usize = 0x00018;
    pub const MDIC: usize = 0x00020;
    pub const FCAL: usize = 0x00028;
    pub const FCAH: usize = 0x0002c;
    pub const FCT: usize = 0x00030;
    pub const VET: usize = 0x00038;
    pub const ICR: usize = 0x000c0;
    pub const ITR: usize = 0x000c4;
    pub const ICS: usize = 0x000c8;
    pub const IMS: usize = 0x000d0;
    pub const IMC: usize = 0x000d8;
    pub const EIAC_82574: usize = 0x000dc;
    pub const IAM: usize = 0x000e0;
    pub const IVAR: usize = 0x000e4;
    pub const RCTL: usize = 0x00100;
    pub const FCTTV: usize = 0x00170;
    pub const TCTL: usize = 0x00400;
    pub const AIT: usize = 0x00458;
    pub const EXTCNF_CTRL: usize = 0x00f00;
    pub const PBA: usize = 0x01000;
    pub const EEMNGCTL: usize = 0x01010;
    pub const PBA_ECC: usize = 0x01100;
    pub const FCRTL: usize = 0x02160;
    pub const FCRTH: usize = 0x02168;
    pub const RDBAL: usize = 0x02800;
    pub const RDBAH: usize = 0x02804;
    pub const RDLEN: usize = 0x02808;
    pub const RDH: usize = 0x02810;
    pub const RDT: usize = 0x02818;
    pub const RDTR: usize = 0x02820;
    pub const RADV: usize = 0x0282c;
    pub const TDBAL: usize = 0x03800;
    pub const TDBAH: usize = 0x03804;
    pub const TDLEN: usize = 0x03808;
    pub const TDH: usize = 0x03810;
    pub const TDT: usize = 0x03818;
    pub const TIDV: usize = 0x03820;
    pub const TADV: usize = 0x0382c;
    pub const COLC: usize = 0x04028;
    pub const TPT: usize = 0x040d4;
    pub const RXCSUM: usize = 0x05000;
    pub const RFCTL: usize = 0x05008;
    pub const MTA: usize = 0x05200;
    pub const VFTA: usize = 0x05600;
    pub const WUC: usize = 0x05800;
    pub const MANC: usize = 0x05820;
    pub const MANC2H: usize = 0x05860;
    pub const GCR: usize = 0x05b00;
    pub const FACTPS: usize = 0x05b30;
    pub const SWSM: usize = 0x05b50;
    pub const FWSM: usize = 0x05b54;
    pub const SWSM2: usize = 0x05b58;
    pub const GCR2: usize = 0x05b64;

    /// The counters, which reading clears, in the order Linux does it
    /// (`e1000_clear_hw_cntrs_82571`).
    pub const COUNTERS: [usize; 67] = [
        0x04000, 0x04008, 0x04010, 0x04014, 0x04018, 0x0401c, 0x04020, 0x04028, 0x04030, 0x04038,
        0x04040, 0x04048, 0x0404c, 0x04050, 0x04054, 0x04058, 0x04074, 0x04078, 0x0407c, 0x04080,
        0x04088, 0x0408c, 0x04090, 0x04094, 0x040a0, 0x040a4, 0x040a8, 0x040ac, 0x040b0, 0x040c0,
        0x040c4, 0x040c8, 0x040cc, 0x040d0, 0x040d4, 0x040f0, 0x040f4, 0x0405c, 0x04060, 0x04064,
        0x04068, 0x0406c, 0x04070, 0x040d8, 0x040dc, 0x040e0, 0x040e4, 0x040e8, 0x040ec, 0x04004,
        0x0400c, 0x04034, 0x0403c, 0x040f8, 0x040fc, 0x040b4, 0x040b8, 0x040bc, 0x04100, 0x04124,
        0x04104, 0x04108, 0x0410c, 0x04110, 0x04118, 0x0411c, 0x04120,
    ];

    /// Interrupt throttling of MSI-X vector `n`.
    pub const fn eitr_82574(n: usize) -> usize {
        0x000e8 + 4 * n
    }
    pub const fn rxdctl(queue: usize) -> usize {
        0x02828 + 0x100 * queue
    }
    pub const fn txdctl(queue: usize) -> usize {
        0x03828 + 0x100 * queue
    }
    pub const fn tarc(queue: usize) -> usize {
        0x03840 + 0x100 * queue
    }
    /// Receive address `n`, its low half.
    pub const fn ral(n: usize) -> usize {
        0x05400 + 8 * n
    }
    pub const fn rah(n: usize) -> usize {
        0x05404 + 8 * n
    }
    pub const fn mdef(n: usize) -> usize {
        0x05890 + 4 * n
    }
}

/// How much of the BAR the driver needs: up to the management interface.
pub const REGISTERS_LEN: usize = 0x06000;

pub mod ctrl {
    pub const GIO_MASTER_DISABLE: u32 = 1 << 2;
    pub const SLU: u32 = 1 << 6;
    pub const FRCSPD: u32 = 1 << 11;
    pub const FRCDPX: u32 = 1 << 12;
    pub const RST: u32 = 1 << 26;
    pub const RFCE: u32 = 1 << 27;
    pub const TFCE: u32 = 1 << 28;
    pub const VME: u32 = 1 << 30;
    pub const PHY_RST: u32 = 1 << 31;
}

pub mod status {
    pub const FD: u32 = 1 << 0;
    pub const FUNC_MASK: u32 = 0xc;
    pub const FUNC_SHIFT: u32 = 2;
    pub const TXOFF: u32 = 1 << 4;
    pub const SPEED_100: u32 = 1 << 6;
    pub const SPEED_1000: u32 = 1 << 7;
    pub const GIO_MASTER_ENABLE: u32 = 1 << 19;
}

pub mod ctrl_ext {
    pub const EE_RST: u32 = 1 << 13;
    pub const DMA_DYN_CLK_EN: u32 = 1 << 19;
    pub const EIAME: u32 = 1 << 24;
    pub const IAME: u32 = 1 << 27;
    pub const DRV_LOAD: u32 = 1 << 28;
    pub const PBA_CLR: u32 = 1 << 31;
}

pub mod eecd {
    pub const REQ: u32 = 1 << 6;
    pub const GNT: u32 = 1 << 7;
    pub const AUTO_RD: u32 = 1 << 9;
    pub const SIZE_EX_MASK: u32 = 0x7800;
    pub const SIZE_EX_SHIFT: u32 = 11;
    pub const AUPDEN: u32 = 1 << 20;
}

/// `EERD`: a read of a word of the NVM.
pub mod nvm_rw {
    pub const START: u32 = 1 << 0;
    pub const DONE: u32 = 1 << 1;
    pub const ADDR_SHIFT: u32 = 2;
    pub const DATA_SHIFT: u32 = 16;
}

pub mod mdic {
    pub const REG_MASK: u32 = 0x001f_0000;
    pub const REG_SHIFT: u32 = 16;
    pub const PHY_SHIFT: u32 = 21;
    pub const OP_WRITE: u32 = 1 << 26;
    pub const OP_READ: u32 = 1 << 27;
    pub const READY: u32 = 1 << 28;
    pub const ERROR: u32 = 1 << 30;
}

/// Interrupt causes: `ICR`, `ICS`, `IMS` and `IMC`.
pub mod icr {
    pub const TXDW: u32 = 1 << 0;
    pub const LSC: u32 = 1 << 2;
    pub const RXSEQ: u32 = 1 << 3;
    pub const RXDMT0: u32 = 1 << 4;
    pub const RXO: u32 = 1 << 6;
    pub const RXT0: u32 = 1 << 7;
    pub const MDAC: u32 = 1 << 9;
    pub const SRPD: u32 = 1 << 16;
    pub const ACK: u32 = 1 << 17;
    pub const MNG: u32 = 1 << 18;
    pub const RXQ0: u32 = 1 << 20;
    pub const TXQ0: u32 = 1 << 22;
    pub const OTHER: u32 = 1 << 24;
    pub const INT_ASSERTED: u32 = 1 << 31;

    /// `IMS_ENABLE_MASK`: what a single interrupt is for.
    pub const ENABLE_MASK: u32 = RXT0 | TXDW | RXDMT0 | RXSEQ | LSC;
    /// `IMS_OTHER_MASK`: what the third MSI-X vector is for.
    pub const OTHER_MASK: u32 = LSC | RXO | MDAC | SRPD | ACK | MNG;
}

/// `E1000_IVAR_INT_ALLOC_VALID`.
pub const IVAR_INT_ALLOC_VALID: u32 = 0x8;

pub mod rctl {
    pub const EN: u32 = 1 << 1;
    pub const SBP: u32 = 1 << 2;
    pub const UPE: u32 = 1 << 3;
    pub const MPE: u32 = 1 << 4;
    pub const LPE: u32 = 1 << 5;
    /// The buffer size; none set is 2048 bytes.
    pub const SZ_MASK: u32 = 0x0003_0000;
    pub const MO_MASK: u32 = 0x3000;
    pub const BAM: u32 = 1 << 15;
    pub const VFE: u32 = 1 << 18;
    pub const CFIEN: u32 = 1 << 19;
    pub const BSEX: u32 = 1 << 25;
    pub const SECRC: u32 = 1 << 26;
}

pub mod tctl {
    pub const EN: u32 = 1 << 1;
    pub const PSP: u32 = 1 << 3;
    pub const CT: u32 = 0x0ff0;
    pub const COLD: u32 = 0x003f_f000;
    pub const RTLC: u32 = 1 << 24;
    pub const MULR: u32 = 1 << 28;
    pub const COLLISION_THRESHOLD: u32 = 15 << 4;
    pub const COLLISION_DISTANCE: u32 = 63 << 12;
}

pub mod txdctl {
    pub const PTHRESH: u32 = 0x3f;
    pub const HTHRESH: u32 = 0x3f00;
    pub const WTHRESH: u32 = 0x003f_0000;
    pub const FULL_TX_DESC_WB: u32 = 0x0101_0000;
    pub const COUNT_DESC: u32 = 1 << 22;
    /// `E1000_TXDCTL_DMA_BURST_ENABLE`: granularity in descriptors, write
    /// back one by one, prefetch when one is there and 31 or fewer are
    /// cached.
    pub const DMA_BURST_ENABLE: u32 = 1 << 24 | COUNT_DESC | 1 << 16 | 1 << 8 | 0x1f;
}

/// `E1000_RXDCTL_DMA_BURST_ENABLE`: granularity in descriptors, write back
/// four at a time, prefetch 32.
pub const RXDCTL_DMA_BURST_ENABLE: u32 = 1 << 24 | 4 << 16 | 4 << 8 | 0x20;

/// `TIDV` and `RDTR`: flush the descriptors that wait to be written back.
pub const DELAY_FPD: u32 = 1 << 31;

/// `TARC`: the speed mode bit.
pub const TARC_SPEED_MODE: u32 = 1 << 21;

pub mod rfctl {
    pub const ACK_DIS: u32 = 1 << 12;
    pub const EXTEN: u32 = 1 << 15;
    pub const IPV6_EX_DIS: u32 = 1 << 16;
    pub const NEW_IPV6_EXT_DIS: u32 = 1 << 17;
}

/// `RXCSUM`: checksums of TCP and UDP.
pub const RXCSUM_TUOFL: u32 = 1 << 9;

/// `GCR`: go to L1 without the receiver in L0s.
pub const GCR_L1_ACT_WITHOUT_L0S_RX: u32 = 1 << 27;

/// `PBA_ECC`: correct errors.
pub const PBA_ECC_CORR_EN: u32 = 1 << 0;

pub mod swsm {
    pub const SMBI: u32 = 1 << 0;
    pub const SWESMBI: u32 = 1 << 1;
    pub const DRV_LOAD: u32 = 1 << 3;
    /// In `SWSM2`.
    pub const LOCK: u32 = 1 << 1;
}

/// `EXTCNF_CTRL`: the driver has the MDIO bus.
pub const EXTCNF_CTRL_MDIO_SW_OWNERSHIP: u32 = 1 << 5;

/// `EEMNGCTL`: the PHY of port 0 is configured.
pub const NVM_CFG_DONE_PORT_0: u32 = 1 << 18;

pub mod manc {
    pub const RCV_TCO_EN: u32 = 1 << 17;
    pub const BLK_PHY_RST_ON_IDE: u32 = 1 << 18;
    pub const EN_MNG2HOST: u32 = 1 << 21;
    /// In `MANC2H`.
    pub const TO_HOST_PORT_623: u32 = 1 << 5;
    pub const TO_HOST_PORT_664: u32 = 1 << 6;
    /// In `MDEF`.
    pub const MDEF_PORT_623: u32 = 1 << 11;
    pub const MDEF_PORT_664: u32 = 1 << 10;
}

/// `FACTPS`: management's clock is gated.
pub const FACTPS_MNGCG: u32 = 1 << 29;

pub mod fwsm {
    pub const MODE_MASK: u32 = 0xe;
    pub const MODE_SHIFT: u32 = 1;
}

/// `RAH`: the address is valid.
pub const RAH_AV: u32 = 1 << 31;

/// `FCRTL`: send XON.
pub const FCRTL_XONE: u32 = 1 << 31;

/// Descriptors.
pub mod desc {
    /// Both kinds are 16 bytes.
    pub const LEN: usize = 16;

    pub const RXD_STAT_DD: u32 = 1 << 0;
    pub const RXD_STAT_EOP: u32 = 1 << 1;
    /// `E1000_RXDEXT_ERR_FRAME_ERR_MASK`: CRC, symbol, sequence, carrier
    /// extension and data errors.
    pub const RXDEXT_ERR_FRAME_ERR_MASK: u32 = 0x9700_0000;

    pub const TXD_CMD_EOP: u32 = 1 << 24;
    pub const TXD_CMD_IFCS: u32 = 1 << 25;
    pub const TXD_CMD_RS: u32 = 1 << 27;
    pub const TXD_CMD_IDE: u32 = 1 << 31;
    pub const TXD_STAT_DD: u32 = 1 << 0;
}

/// Words of the NVM.
pub mod nvm {
    pub const COMPAT: u16 = 0x0003;
    pub const INIT_CONTROL2_REG: u16 = 0x000f;
    pub const ALT_MAC_ADDR_PTR: u16 = 0x0037;
    pub const CHECKSUM_REG: u16 = 0x003f;
    /// What the words up to the checksum add up to.
    pub const SUM: u16 = 0xbaba;
    pub const PBA_OFFSET_0: u16 = 8;
    pub const PBA_OFFSET_1: u16 = 9;
    pub const PBA_PTR_GUARD: u16 = 0xfafa;
    /// `INIT_CONTROL2_REG`.
    pub const WORD0F_PAUSE_MASK: u16 = 0x3000;
    pub const WORD0F_ASM_DIR: u16 = 0x2000;
    pub const INIT_CTRL2_MNGM: u16 = 0x6000;
}
