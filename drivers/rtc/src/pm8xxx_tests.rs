// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the Qualcomm PMIC clock, on PMICs whose registers are
//! memory behind a simulated SPMI controller. The alarm's interrupt comes
//! from a GIC here, so that the test can raise it.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use kernel::device::Core;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::rtc::{self, RtcWkAlrm, rtc_time64_to_tm, rtc_tm_to_time64};
use kernel::spmi::{self, ControllerOps};
use kernel::testing::FdtBuilder;

/// Slaves whose registers are memory, with the PM8941-style clock's one
/// behaviour: writing the counter's low byte (written last) loads the
/// counter.
struct Pmic(Mutex<BTreeMap<(u8, u16), u8>>);

impl ControllerOps for Pmic {
    fn read_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result {
        let memory = self.0.lock().unwrap();
        for (at, byte) in buf.iter_mut().enumerate() {
            *byte = *memory.get(&(sid, addr + at as u16)).unwrap_or(&0);
        }
        Ok(())
    }

    fn write_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &[u8]) -> Result {
        let mut memory = self.0.lock().unwrap();
        for (at, byte) in buf.iter().enumerate() {
            memory.insert((sid, addr + at as u16), *byte);
        }
        if addr == 0x6040 {
            for at in 0..4 {
                let byte = *memory.get(&(sid, 0x6040 + at)).unwrap_or(&0);
                memory.insert((sid, 0x6048 + at), byte);
            }
        }
        Ok(())
    }
}

static PMIC: Mutex<Option<Arc<Pmic>>> = Mutex::new(None);

struct Controller;

kernel::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,spmi"), ())]
);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = spmi::Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<spmi::Registration, Error> + 'bound {
        let pmic = PMIC.lock().unwrap().clone().ok_or(ENODEV)?;
        spmi::Registration::add(pdev, pmic)
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("test-spmi");

/// Two PMICs with a clock each: the first's may not be set (a phone's),
/// the second's may.
fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,spmi"]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    for (usid, irq, settable) in [(0, 70, false), (4, 71, true)] {
        tree.begin(&format!("pmic@{usid}"));
        tree.strings("compatible", &["qcom,pm8998", "qcom,spmi-pmic"]);
        tree.cells("reg", &[usid, 0]);
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[0]);
        tree.begin("rtc@6000");
        tree.strings("compatible", &["qcom,pm8941-rtc"]);
        tree.cells("reg", &[0x6000, 0x6100]);
        tree.strings("reg-names", &["rtc", "alarm"]);
        tree.cells("interrupt-parent", &[1]);
        tree.cells("interrupts", &[0, irq, 1]);
        if settable {
            tree.flag("allow-set-time");
        }
        tree.end();
        tree.end();
    }
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn pm8xxx_keeps_time_and_raises_alarms() {
    let _serial = crate::SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now: u32 = 1_796_128_496;
    let mut registers = BTreeMap::new();
    for sid in [0u8, 4] {
        for (at, byte) in now.to_le_bytes().into_iter().enumerate() {
            registers.insert((sid, 0x6048 + at as u16), byte);
        }
    }
    let pmic = Arc::new(Pmic(Mutex::new(registers)));
    *PMIC.lock().unwrap() = Some(pmic.clone());
    let register = |sid: u8, addr: u16| *pmic.0.lock().unwrap().get(&(sid, addr)).unwrap_or(&0);

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CONTROLLER);
    bus.populate(tree());
    kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
    crate::rtc_pm8xxx::THIS_MODULE.init_on(bus);
    let indices = rtc::indices();
    assert_eq!(indices.len(), 2, "both clocks registered");
    let phone = rtc::get(indices[0]).unwrap();
    let settable = rtc::get(indices[1]).unwrap();
    // Probe started the counters.
    assert_eq!((register(0, 0x6046), register(4, 0x6046)), (0x80, 0x80));

    let tm = phone.read_time().unwrap();
    assert_eq!(rtc_tm_to_time64(&tm), i64::from(now));
    assert_eq!(
        (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour),
        (126, 11, 1, 12)
    );
    // The phone's counter is left alone; nothing keeps an offset.
    assert_eq!(
        phone.set_time(&rtc_time64_to_tm(1_800_000_000)),
        Err(ENODEV)
    );
    assert_eq!(register(0, 0x6040), 0);

    // An alarm, enabled; it fires, is reported, and is turned off.
    let alarm = RtcWkAlrm {
        enabled: true,
        pending: false,
        time: rtc_time64_to_tm(i64::from(now) + 60),
    };
    phone.set_alarm(&alarm).unwrap();
    assert_eq!(register(0, 0x6146), 0x80);
    let read = phone.read_alarm().unwrap();
    assert!(read.enabled);
    assert_eq!(rtc_tm_to_time64(&read.time), i64::from(now) + 60);
    assert!(kernel::irq::fake::raise(70 + 32));
    assert_eq!(
        phone.take_events(),
        1 << 8 | rtc::events::RTC_IRQF | rtc::events::RTC_AF
    );
    assert_eq!(register(0, 0x6146), 0);
    // Disabling clears the alarm's time.
    phone.alarm_irq_enable(false).unwrap();
    assert_eq!(rtc_tm_to_time64(&phone.read_alarm().unwrap().time), 0);

    // A clock that may be set is set, keeping its alarm on.
    settable
        .set_alarm(&RtcWkAlrm {
            enabled: true,
            pending: false,
            time: rtc_time64_to_tm(1_900_000_000),
        })
        .unwrap();
    settable.set_time(&rtc_time64_to_tm(1_800_000_000)).unwrap();
    assert_eq!(
        rtc_tm_to_time64(&settable.read_time().unwrap()),
        1_800_000_000
    );
    assert_eq!((register(4, 0x6046), register(4, 0x6146)), (0x80, 0x80));

    // Unbinding takes the clocks and the interrupts away.
    let (controller, _, _) = bus
        .devices()
        .into_iter()
        .find(|(_, _, driver)| *driver == Some("test-spmi"))
        .unwrap();
    assert!(bus.unbind(&controller));
    assert!(rtc::indices().is_empty());
    assert!(!kernel::irq::fake::raise(70 + 32));
}
