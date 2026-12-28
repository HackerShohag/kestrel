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

/// Have the recorder told of every device, once for all tests.
fn record() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| register_handler(&RECORDER));
}

/// Take the frames of device `index` out of the log.
fn frames_of(index: u32) -> Vec<Vec<InputValue>> {
    let mut log = RECORDER.log.lock();
    let (mine, others) = core::mem::take(&mut *log)
        .into_iter()
        .partition(|(from, _)| *from == index);
    *log = others;
    let mine: Vec<_> = mine;
    mine.into_iter().map(|(_, frame)| frame).collect()
}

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
    record();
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
    dev.set_capability(EV_ABS, ABS_SND_PROFILE);
    dev.set_abs_params(ABS_X, 0, 100, 4, 0);
    let registration = dev.register().unwrap();
    let device = registration.device().clone();
    let index = device.index();
    assert!(RECORDER.connected.lock().contains(&(index, true)));
    assert_eq!(device.name(), c"pwrkey");
    assert_eq!(device.id().product, 2);
    let types: Vec<u16> = device.capabilities(EV_SYN).unwrap().iter().collect();
    assert_eq!(types, [EV_SYN, EV_KEY, EV_ABS, EV_SW]);
    let axes: Vec<u16> = device.capabilities(EV_ABS).unwrap().iter().collect();
    assert_eq!(axes, [ABS_X, ABS_SND_PROFILE]);
    assert!(early.device().abs_info(ABS_X).is_none(), "no axes");
    assert_eq!(
        device.capabilities(EV_KEY).unwrap().to_bytes().len(),
        KEY_CNT / 8
    );

    let frames = || frames_of(index);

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

    // Axes pass changes only; with fuzz, small ones are noise and middle
    // ones are averaged towards the old value.
    assert_eq!(
        device.abs_info(ABS_X),
        Some(AbsInfo {
            maximum: 100,
            fuzz: 4,
            ..AbsInfo::default()
        })
    );
    device.report_abs(ABS_X, 50);
    device.report_abs(ABS_SND_PROFILE, 2);
    device.report_abs(ABS_SND_PROFILE, 2);
    device.sync();
    assert_eq!(
        frames(),
        [vec![
            value(EV_ABS, ABS_X, 50),
            value(EV_ABS, ABS_SND_PROFILE, 2),
            SYN
        ]]
    );
    device.report_abs(ABS_X, 51);
    device.report_abs(ABS_X, 53);
    device.sync();
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    device.report_abs(ABS_X, 57);
    device.sync();
    assert_eq!(frames(), [vec![value(EV_ABS, ABS_X, 53), SYN]]);
    assert_eq!(device.abs_info(ABS_X).unwrap().value, 53);
    // An undeclared axis is dropped; its parameters can still be set, but
    // not the multi-touch slot's.
    device.report_abs(ABS_Y, 1);
    device.sync();
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    let info = AbsInfo::from_bytes(&[7, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!((info.value, info.minimum, info.maximum), (7, -1, 0));
    assert_eq!(AbsInfo::from_bytes(&info.to_bytes()), info);
    assert_eq!(device.set_abs_info(ABS_Y, info), Ok(()));
    assert_eq!(device.abs_info(ABS_Y), Some(info));
    assert_eq!(device.set_abs_info(ABS_MT_SLOT, info), Err(EINVAL));
    assert_eq!(device.set_abs_info(ABS_CNT as u16, info), Err(EINVAL));
    assert_eq!(early.device().set_abs_info(ABS_X, info), Err(EINVAL));

    // A frame that grows longer than the device's frames get (two axes, a
    // report and room for keys) is passed on with a report of its own.
    for i in 0..23 {
        device.report_key(KEY_POWER, 1 - i % 2);
    }
    let long = frames();
    assert_eq!(device.events_per_packet(), 10);
    assert_eq!(long.iter().map(Vec::len).collect::<Vec<_>>(), [11, 11]);
    assert_eq!(long[0].last(), Some(&value(EV_SYN, SYN_REPORT, 1)));
    device.report_key(KEY_POWER, 0);
    device.sync();
    assert_eq!(frames().len(), 1);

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

/// Two slots with positions and pressure, as a small touch screen.
fn touch_screen(name: &CStr, flags: mt::Flags) -> Registration {
    let mut dev = InputDev::new();
    dev.set_name(name).unwrap();
    dev.set_abs_params(ABS_MT_POSITION_X, 0, 1079, 0, 0);
    dev.set_abs_params(ABS_MT_POSITION_Y, 0, 2279, 8, 0);
    dev.set_abs_params(ABS_MT_PRESSURE, 0, 255, 0, 0);
    dev.set_abs_res(ABS_MT_POSITION_X, 15);
    dev.mt_init_slots(3, flags).unwrap();
    dev.mt_init_slots(3, flags).unwrap();
    assert!(dev.mt_init_slots(2, flags).is_err(), "another number");
    dev.register().unwrap()
}

fn touch(device: &InputDevice, slot: usize, x: i32, y: i32) {
    device.mt_slot(slot);
    device.mt_report_slot_state(mt::MT_TOOL_FINGER, true);
    device.report_abs(ABS_MT_POSITION_X, x);
    device.report_abs(ABS_MT_POSITION_Y, y);
    device.report_abs(ABS_MT_PRESSURE, 10 + slot as i32);
}

fn lift(device: &InputDevice, slot: usize) {
    device.mt_slot(slot);
    device.mt_report_slot_state(mt::MT_TOOL_FINGER, false);
}

#[test]
fn fingers_have_slots_and_the_oldest_is_the_pointer() {
    record();
    let registration = touch_screen(c"touch", mt::Flags::DIRECT);
    let device = registration.device().clone();
    let index = device.index();
    let frames = || frames_of(index);
    let abs = |code, v| value(EV_ABS, code, v);
    let end = |device: &InputDevice| {
        device.mt_sync_frame();
        device.sync();
    };

    let axes: Vec<u16> = device.capabilities(EV_ABS).unwrap().iter().collect();
    assert_eq!(
        axes,
        [
            ABS_X,
            ABS_Y,
            ABS_PRESSURE,
            ABS_MT_SLOT,
            ABS_MT_POSITION_X,
            ABS_MT_POSITION_Y,
            ABS_MT_TRACKING_ID,
            ABS_MT_PRESSURE
        ]
    );
    assert_eq!(device.abs_info(ABS_X).unwrap().resolution, 15);
    assert_eq!(device.abs_info(ABS_Y).unwrap().fuzz, 0, "filtered once");
    assert!(device.properties().test(INPUT_PROP_DIRECT));
    assert!(!device.properties().test(INPUT_PROP_POINTER));
    assert_eq!(device.mt_values(ABS_MT_TRACKING_ID).unwrap(), [-1; 3]);
    assert!(device.mt_values(ABS_X).is_none());
    // 3 slots, a report, 3 plain axes, 5 in slots, and keys.
    assert_eq!(device.events_per_packet(), 3 + 1 + 3 + 5 * 3 + 7);

    // The first finger, in slot 0: nobody has to be told the slot.
    touch(&device, 0, 100, 200);
    lift(&device, 1);
    end(&device);
    assert_eq!(
        frames(),
        [vec![
            abs(ABS_MT_TRACKING_ID, 0),
            abs(ABS_MT_POSITION_X, 100),
            abs(ABS_MT_POSITION_Y, 200),
            abs(ABS_MT_PRESSURE, 10),
            value(EV_KEY, BTN_TOUCH, 1),
            abs(ABS_X, 100),
            abs(ABS_Y, 200),
            abs(ABS_PRESSURE, 10),
            SYN
        ]]
    );
    // A second finger; the first does not move, so its slot is not named.
    // Nor does the pointer.
    touch(&device, 0, 100, 201);
    touch(&device, 2, 500, 600);
    end(&device);
    assert_eq!(
        frames(),
        [vec![
            abs(ABS_MT_SLOT, 2),
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_X, 500),
            abs(ABS_MT_POSITION_Y, 600),
            abs(ABS_MT_PRESSURE, 12),
            SYN
        ]]
    );
    assert_eq!(device.mt_values(ABS_MT_POSITION_X).unwrap(), [100, 0, 500]);
    assert_eq!(device.abs_info(ABS_MT_SLOT).unwrap().value, 2);
    // The first lifts: the pointer is the other one.
    lift(&device, 0);
    touch(&device, 2, 500, 600);
    end(&device);
    assert_eq!(
        frames(),
        [vec![
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, -1),
            abs(ABS_X, 500),
            abs(ABS_Y, 600),
            abs(ABS_PRESSURE, 12),
            SYN
        ]]
    );
    // A slot there is not leaves the selected one.
    device.mt_slot(7);
    device.report_abs(ABS_MT_POSITION_X, 501);
    device.sync();
    assert_eq!(
        frames(),
        [vec![abs(ABS_MT_SLOT, 2), abs(ABS_MT_POSITION_X, 501), SYN]]
    );
    // The device goes: its keys go up.
    drop(registration);
    assert_eq!(frames(), [vec![value(EV_KEY, BTN_TOUCH, 0), SYN]]);
    assert!(RECORDER.connected.lock().contains(&(index, false)));
}

#[test]
fn a_touch_pad_counts_fingers_and_drops_the_forgotten() {
    record();
    let flags = mt::Flags::POINTER | mt::Flags::DROP_UNUSED;
    let registration = touch_screen(c"pad", flags);
    let device = registration.device();
    let keys = || device.state(EV_KEY).unwrap().iter().collect::<Vec<u16>>();
    let keybits: Vec<u16> = device.capabilities(EV_KEY).unwrap().iter().collect();
    assert_eq!(
        keybits,
        [
            BTN_TOOL_FINGER,
            BTN_TOUCH,
            BTN_TOOL_DOUBLETAP,
            BTN_TOOL_TRIPLETAP
        ]
    );
    touch(device, 0, 1, 1);
    touch(device, 1, 2, 2);
    device.mt_sync_frame();
    assert_eq!(keys(), [BTN_TOUCH, BTN_TOOL_DOUBLETAP]);
    // The next frame knows only one of them.
    touch(device, 1, 2, 2);
    device.mt_sync_frame();
    assert_eq!(keys(), [BTN_TOOL_FINGER, BTN_TOUCH]);
    assert_eq!(device.mt_values(ABS_MT_TRACKING_ID).unwrap(), [-1, 1, -1]);
    device.mt_sync_frame();
    assert_eq!(keys(), [] as [u16; 0]);
    device.sync();
    // Identifiers go on, and come round.
    for id in 2..=mt::TRKID_MAX + 1 {
        touch(device, 0, 1, 1);
        let ids = device.mt_values(ABS_MT_TRACKING_ID).unwrap();
        assert_eq!(ids[0], id & mt::TRKID_MAX);
        lift(device, 0);
    }
}

#[test]
fn a_held_key_repeats_until_a_key_goes_up() {
    record();
    let mut dev = InputDev::new();
    dev.set_name(c"repeating").unwrap();
    dev.set_capability(EV_KEY, KEY_POWER);
    dev.set_capability(EV_KEY, KEY_VOLUMEUP);
    dev.enable_autorepeat();
    let registration = dev.register().unwrap();
    let device = registration.device().clone();
    let index = device.index();
    let frames = || frames_of(index);
    // Other tests move the clock: times count from when a key is due.
    let ms = Duration::from_millis;
    let due = || device.repeat_key(Duration::ZERO);
    let repeated = |code| vec![value(EV_KEY, code, 2), value(EV_SYN, SYN_REPORT, 1)];

    // The delay, then a period between repeats.
    let before = crate::time::now();
    device.report_key(KEY_POWER, 1);
    device.sync();
    assert_eq!(frames(), [vec![value(EV_KEY, KEY_POWER, 1), SYN]]);
    let first = due().unwrap();
    assert!(first >= before + ms(250));
    assert_eq!(device.repeat_key(first - ms(1)), Some(first));
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    assert_eq!(device.repeat_key(first), Some(first + ms(33)));
    assert_eq!(device.repeat_key(first + ms(10)), Some(first + ms(33)));
    assert_eq!(device.repeat_key(first + ms(40)), Some(first + ms(73)));
    assert_eq!(frames(), [repeated(KEY_POWER), repeated(KEY_POWER)]);

    // The last key down is the one that repeats; any key up ends it.
    device.report_key(KEY_VOLUMEUP, 1);
    device.sync();
    frames();
    assert!(device.repeat_key(due().unwrap()).is_some());
    assert_eq!(frames(), [repeated(KEY_VOLUMEUP)]);
    device.report_key(KEY_POWER, 0);
    device.sync();
    frames();
    assert_eq!(due(), None);
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    device.report_key(KEY_VOLUMEUP, 0);
    device.sync();
    frames();

    // Other times, told to whoever reads; none for a period of 0, and a
    // negative one changes nothing.
    device.set_autorepeat(100, -5).unwrap();
    assert_eq!(device.autorepeat(), Some((100, 33)));
    device.set_autorepeat(100, 0).unwrap();
    device.sync();
    assert_eq!(
        frames(),
        [vec![
            value(EV_REP, REP_DELAY, 100),
            value(EV_REP, REP_PERIOD, 0),
            SYN
        ]]
    );
    device.report_key(KEY_POWER, 1);
    device.sync();
    assert_eq!(due(), None);

    // A period of 0 while a key repeats: it is sent once more.
    device.set_autorepeat(100, 10).unwrap();
    device.report_key(KEY_VOLUMEUP, 1);
    device.sync();
    device.set_autorepeat(100, 0).unwrap();
    device.sync();
    frames();
    assert_eq!(device.repeat_key(due().unwrap()), None);
    assert_eq!(frames(), [repeated(KEY_VOLUMEUP)]);
    device.report_key(KEY_VOLUMEUP, 0);
    device.sync();

    // A device that is gone repeats nothing, and one that never did
    // neither.
    device.set_autorepeat(100, 10).unwrap();
    device.report_key(KEY_VOLUMEUP, 1);
    device.sync();
    assert!(due().is_some());
    drop(registration);
    frames();
    assert_eq!(due(), None);
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    let registration = touch_screen(c"no repeat", mt::Flags::DIRECT);
    let device = registration.device();
    assert_eq!(device.autorepeat(), None);
    assert_eq!(device.set_autorepeat(1, 1), Err(EINVAL));
    device.report_key(BTN_TOUCH, 1);
    device.sync();
    assert_eq!(device.repeat_key(Duration::ZERO), None);
}
