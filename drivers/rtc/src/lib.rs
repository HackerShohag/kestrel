// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Real-time clock drivers, translated from Linux 7.3.5's `drivers/rtc`
//! onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod rtc_pl031;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&rtc_pl031::THIS_MODULE];

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use kernel::io::fake;
    use kernel::platform::Bus;
    use kernel::rtc::{self, RtcWkAlrm, rtc_time64_to_tm, rtc_tm_to_time64};
    use kernel::testing::FdtBuilder;

    /// A PL031 as QEMU models it: a seconds counter, a match register,
    /// the alarm interrupt bits and the PrimeCell IDs.
    fn pl031(at: usize, now: Arc<AtomicU32>) -> Arc<fake::Region> {
        let region = fake::add(at, 0x1000);
        for (index, id) in [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1]
            .iter()
            .enumerate()
        {
            region.set(0xfe0 + 4 * index, 4, *id);
        }
        region.set_model(Box::new(move |region, offset, _, write| {
            match (offset, write) {
                (0x00, None) => Some(u64::from(now.load(Ordering::Acquire))),
                (0x08, Some(value)) => {
                    now.store(value as u32, Ordering::Release);
                    Some(0)
                }
                // Masked status: raw status and mask.
                (0x18, None) => Some(region.get(0x14, 4) & region.get(0x10, 4)),
                // Clear: drop the raw bits written.
                (0x1c, Some(value)) => {
                    region.set(0x14, 4, region.get(0x14, 4) & !value);
                    Some(0)
                }
                _ => None,
            }
        }));
        region
    }

    fn tree(at: u32) -> kestrel_core::fdt::Fdt<'static> {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.begin("intc@8000000");
        tree.strings("compatible", &["arm,gic-v3"]);
        tree.cells("#interrupt-cells", &[3]);
        tree.flag("interrupt-controller");
        tree.cells("phandle", &[1]);
        tree.end();
        tree.begin(&format!("pl031@{at:x}"));
        tree.strings("compatible", &["arm,pl031", "arm,primecell"]);
        tree.cells("reg", &[at, 0x1000]);
        tree.cells("interrupt-parent", &[1]);
        tree.cells("interrupts", &[0, 102, 4]);
        tree.end();
        tree.end();
        tree.finish()
    }

    #[test]
    fn pl031_keeps_time_and_raises_alarms() {
        let now = Arc::new(AtomicU32::new(1_796_128_496));
        let region = pl031(0x7710_0000, now.clone());
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.populate(tree(0x7710_0000));
        crate::rtc_pl031::THIS_MODULE.init_on(bus);
        assert_eq!(bus.devices()[1].2, Some("rtc-pl031"));
        // The counter was enabled.
        assert_eq!(region.get(0x0c, 4) & 1, 1);

        let index = *rtc::indices().last().unwrap();
        let clock = rtc::get(index).unwrap();
        let tm = clock.read_time().unwrap();
        assert_eq!(
            (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour),
            (126, 11, 1, 12)
        );

        let later = rtc_time64_to_tm(1_800_000_000);
        clock.set_time(&later).unwrap();
        assert_eq!(now.load(Ordering::Acquire), 1_800_000_000);
        // Beyond what 32 bits of seconds hold.
        assert!(clock.set_time(&rtc_time64_to_tm(5_000_000_000)).is_err());

        let alarm = RtcWkAlrm {
            enabled: true,
            pending: false,
            time: rtc_time64_to_tm(1_800_000_060),
        };
        clock.set_alarm(&alarm).unwrap();
        assert_eq!(region.get(0x04, 4), 1_800_000_060);
        let read = clock.read_alarm().unwrap();
        assert!(read.enabled && !read.pending);
        assert_eq!(rtc_tm_to_time64(&read.time), 1_800_000_060);

        // The alarm fires: the handler acknowledges it and reports it.
        region.set(0x14, 4, 1);
        assert!(kernel::irq::fake::raise(102 + 32));
        assert_eq!(region.get(0x14, 4), 0);
        assert_eq!(clock.take_events(), 1 << 8 | 0xa0);

        // Unbinding takes the clock and the interrupt away.
        assert!(bus.unbind(c"77100000.pl031"));
        assert!(rtc::get(index).is_none());
        assert!(!kernel::irq::fake::raise(102 + 32));
        // A clock somebody still holds refuses access; the registers go
        // when the last holder lets go.
        assert!(clock.read_time().is_err());
        drop(clock);
        assert!(!region.is_claimed());
    }
}
