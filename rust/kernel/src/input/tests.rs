// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use rust_alloc::vec;

use super::*;

/// A handler that records what it is given.
struct Recorder {
    log: SpinLock<Vec<(u32, Vec<InputValue>)>>,
    connected: SpinLock<Vec<(u32, bool)>>,
}

impl Handler for Recorder {
    fn connect(&self, device: &Arc<InputDevice>) {
        self.connected.lock().push((device.index(), true));
    }
    fn disconnect(&self, device: &Arc<InputDevice>) {
        self.connected.lock().push((device.index(), false));
    }
    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        self.log.lock().push((device.index(), frame.to_vec()));
    }
}

static RECORDER: Recorder = Recorder {
    log: SpinLock::__new(Vec::new()),
    connected: SpinLock::__new(Vec::new()),
};

fn value(r#type: u16, code: u16, value: i32) -> InputValue {
    InputValue {
        r#type,
        code,
        value,
    }
}

const SYN: InputValue = InputValue {
    r#type: EV_SYN,
    code: SYN_REPORT,
    value: 0,
};

#[test]
fn devices_report_frames_of_changes_to_their_handlers() {
    let mut dev = InputDev::new();
    assert_eq!(dev.set_capability(EV_KEY, KEY_POWER), ());
    assert!(dev.register().is_err(), "a device needs a name");

    let mut early = InputDev::new();
    early.set_name(c"early").unwrap();
    let early = early.register().unwrap();
    // A handler registered later is connected to the devices there.
    register_handler(&RECORDER);
    assert!(
        RECORDER
            .connected
            .lock()
            .contains(&(early.device().index(), true))
    );

    let mut dev = InputDev::new();
    dev.set_name(c"pwrkey").unwrap();
    dev.set_phys(c"pwrkey/input0").unwrap();
    dev.set_id(InputId {
        bustype: BUS_HOST,
        vendor: 1,
        product: 2,
        version: 3,
    });
    dev.set_capability(EV_KEY, KEY_POWER);
    dev.set_capability(EV_SW, SW_LID);
    dev.set_capability(EV_ABS, 0);
    let registration = dev.register().unwrap();
    let device = registration.device().clone();
    let index = device.index();
    assert!(RECORDER.connected.lock().contains(&(index, true)));
    assert_eq!(device.name(), c"pwrkey");
    assert_eq!(device.id().product, 2);
    let types: Vec<u16> = device.capabilities(EV_SYN).unwrap().iter().collect();
    assert_eq!(types, [EV_SYN, EV_KEY, EV_SW], "EV_ABS is refused");
    assert_eq!(
        device.capabilities(EV_KEY).unwrap().to_bytes().len(),
        KEY_CNT / 8
    );

    let frames = || -> Vec<Vec<InputValue>> {
        core::mem::take(&mut *RECORDER.log.lock())
            .into_iter()
            .filter(|(from, _)| *from == index)
            .map(|(_, frame)| frame)
            .collect()
    };

    // A key down twice is one change; an undeclared key is dropped.
    device.report_key(KEY_POWER, 1);
    device.report_key(KEY_POWER, 1);
    device.report_key(KEY_VOLUMEUP, 1);
    device.sync();
    assert_eq!(frames(), [vec![value(EV_KEY, KEY_POWER, 1), SYN]]);
    assert!(device.state(EV_KEY).unwrap().test(KEY_POWER));

    // A report that ends an empty frame is not passed on.
    device.report_key(KEY_POWER, 1);
    device.sync();
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);

    device.report_switch(SW_LID, 1);
    device.sync();
    assert_eq!(frames(), [vec![value(EV_SW, SW_LID, 1), SYN]]);

    // A frame that grows too long is passed on with a report of its own.
    for i in 0..70 {
        device.report_key(KEY_POWER, i % 2);
    }
    let long = frames();
    assert_eq!(long.len(), 1);
    assert_eq!(long[0].len(), MAX_VALS - 1);
    assert_eq!(long[0].last(), Some(&SYN));

    // Unregistering releases the key held down, then disconnects.
    device.report_key(KEY_POWER, 1);
    device.sync();
    frames();
    drop(registration);
    assert_eq!(frames(), [vec![value(EV_KEY, KEY_POWER, 0), SYN]]);
    assert!(RECORDER.connected.lock().contains(&(index, false)));
    assert!(get(index).is_none());
    // A stale handle reports nothing.
    device.report_key(KEY_POWER, 1);
    device.sync();
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
}
