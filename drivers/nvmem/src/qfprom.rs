// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2015 Srinivas Kandagatla <srinivas.kandagatla@linaro.org>

// Translated in part from Linux 7.3.5's drivers/nvmem/qfprom.c, which is
// GPL-2.0.

//! Qualcomm's QFPROM: the fuses that hold a chip's calibration values.
//!
//! Only the corrected values are read, a word at a time. Blowing fuses is
//! left out on purpose: it cannot be undone, and nothing here needs it.

use alloc::string::String;
use alloc::sync::Arc;

use kernel::device::Core;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::nvmem::{self, CellInfo, Config, NvmemOps};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;

const WORD: u32 = 4;

struct Fuses(DevresIoMem);

impl NvmemOps for Fuses {
    /// `qfprom_reg_read`.
    fn reg_read(&self, offset: u32, val: &mut [u8]) -> Result {
        let io = self.0.try_access().ok_or(ENODEV)?;
        for (index, word) in val.chunks_mut(WORD as usize).enumerate() {
            let value = (&*io).try_read32(offset as usize + index * WORD as usize)?;
            word.copy_from_slice(&value.to_le_bytes()[..word.len()]);
        }
        Ok(())
    }

    /// `qfprom_fixup_dt_cell_info`: align reads to a word.
    fn fixup_dt_cell_info(&self, cell: &mut CellInfo) {
        let byte_offset = cell.offset % WORD;
        cell.bit_offset += byte_offset * 8;
        cell.offset -= byte_offset;
        if byte_offset != 0 && cell.nbits == 0 {
            cell.nbits = cell.bytes.saturating_mul(8);
        }
    }
}

pub struct Qfprom;

/// Bound fuses: offered to consumers until unbind.
pub struct QfpromData {
    _registration: nvmem::Registration,
}

kernel::of_device_table!(
    QFPROM_OF_MATCH,
    <Qfprom as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"qcom,qfprom"), ())]
);

impl platform::Driver for Qfprom {
    type IdInfo = ();
    type Data<'bound> = QfpromData;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&QFPROM_OF_MATCH);

    /// `qfprom_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<QfpromData, Error> + 'bound {
        let node = pdev.as_ref().fwnode().ok_or(ENODEV)?;
        let resource = pdev.resource_by_index(0).ok_or(ENODEV)?;
        let size = usize::try_from(resource.size())?;
        let io = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap()?
            .into_devres()?;
        let registration = nvmem::register(
            node,
            Config {
                name: String::from("qfprom"),
                size,
                stride: WORD,
                word_size: WORD,
                ops: Arc::new(Fuses(io)),
            },
        )?;
        Ok(QfpromData {
            _registration: registration,
        })
    }
}

kernel::module_platform_driver! {
    type: Qfprom,
    name: "qcom,qfprom",
    authors: ["Srinivas Kandagatla <srinivas.kandagatla@linaro.org>"],
    description: "Qualcomm QFPROM driver",
    license: "GPL v2",
}

#[cfg(test)]
mod tests {
    use kernel::device::property::FwNode;
    use kernel::io::fake;
    use kernel::nvmem::NvmemCell;
    use kernel::platform::{Adapter, Bus};
    use kernel::testing::FdtBuilder;

    use super::*;

    /// The SDM845's node with the trim value of the first USB PHY.
    #[test]
    fn a_trim_value_is_read_from_the_fuses() {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.begin("soc");
        tree.strings("compatible", &["simple-bus"]);
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.flag("ranges");
        tree.begin("qfprom@784000");
        tree.strings("compatible", &["qcom,sdm845-qfprom", "qcom,qfprom"]);
        tree.cells("reg", &[0x78_4000, 0x8ff]);
        tree.begin("hstx-trim-primary@1eb");
        tree.cells("reg", &[0x1eb, 1]);
        tree.cells("bits", &[1, 4]);
        tree.cells("phandle", &[7]);
        tree.end();
        tree.end();
        tree.end();
        tree.begin("phy");
        tree.cells("nvmem-cells", &[7]);
        tree.end();
        tree.end();
        let tree = tree.finish();
        let fuses = fake::add(0x78_4000, 0x8ff);
        fuses.set(0x1e8, 4, 0xd5_00_00_00);

        static ADAPTER: Adapter<Qfprom> = Adapter::new("qcom,qfprom");
        let bus: &'static Bus = std::boxed::Box::leak(std::boxed::Box::new(Bus::new()));
        bus.register(&ADAPTER);
        bus.populate(tree);
        let phy = FwNode::root(tree)
            .unwrap()
            .get_child_by_name(c"phy")
            .unwrap();
        // 0xd5 is 0b1101_0101: bits 1 to 4 are 0b1010.
        let cell = NvmemCell::of_get(&phy, None).unwrap();
        assert_eq!(cell.read().unwrap()[0], 0b1010);
        bus.unbind(c"784000.qfprom");
        assert_eq!(NvmemCell::of_get(&phy, None).err(), Some(EPROBE_DEFER));
        // A cell held across the unbind no longer reaches the fuses.
        assert_eq!(cell.read(), Err(ENODEV));
    }
}
