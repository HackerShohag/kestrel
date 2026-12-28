// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the input core and `/dev/input/eventN`, with a device of
//! its own: frames reach every client whole, writes inject events, a grab
//! keeps them to one client, axes are read and set, an overflow says so,
//! and a client of a device that went away is told.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use kernel::input::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y, AbsInfo,
    BTN_TOUCH, BUS_HOST, EV_ABS, EV_KEY, EV_SW, EV_SYN, InputDev, InputId, KEY_POWER, SW_LID,
    SYN_DROPPED, SYN_REPORT, mt,
};
use kestrel_linux::evdev::{self, EVENT_SIZE, EVIOCGRAB, EVIOCGVERSION};
use kestrel_linux::file::File;
use kestrel_vfs::Errno;

/// A request that reads `size` bytes, `_IOR('E', nr, size)`.
fn ior(nr: u32, size: u32) -> u32 {
    0x8000_0000 | size << 16 | u32::from(b'E') << 8 | nr
}

/// The events in `bytes`: type, code, value.
pub(super) fn events(bytes: &[u8]) -> Vec<(u16, u16, i32)> {
    bytes
        .as_chunks::<EVENT_SIZE>()
        .0
        .iter()
        .map(|event| {
            (
                u16::from_le_bytes([event[16], event[17]]),
                u16::from_le_bytes([event[18], event[19]]),
                i32::from_le_bytes([event[20], event[21], event[22], event[23]]),
            )
        })
        .collect()
}

pub(super) fn read_all(file: &dyn File) -> Result<Vec<u8>, Errno> {
    let mut buffer = alloc::vec![0u8; EVENT_SIZE * 128];
    let read = file.try_read(&mut buffer)?;
    buffer.truncate(read);
    Ok(buffer)
}

fn event(r#type: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
    let mut bytes = [0u8; EVENT_SIZE];
    bytes[16..18].copy_from_slice(&r#type.to_le_bytes());
    bytes[18..20].copy_from_slice(&code.to_le_bytes());
    bytes[20..24].copy_from_slice(&value.to_le_bytes());
    bytes
}

const SYN: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);

pub fn evdev_delivers_frames() -> Result<(), String> {
    let mut dev = InputDev::new();
    dev.set_name(c"kestrel-selftest")
        .map_err(|error| format!("{error:?}"))?;
    dev.set_id(InputId {
        bustype: BUS_HOST,
        vendor: 0x1209,
        product: 1,
        version: 1,
    });
    dev.set_capability(EV_KEY, KEY_POWER);
    dev.set_capability(EV_SW, SW_LID);
    dev.set_abs_params(ABS_X, 0, 255, 0, 0);
    let registration = dev.register().map_err(|error| format!("{error:?}"))?;
    let device = registration.device().clone();
    let number = evdev::number(&device).ok_or("no eventN")?;
    let a = evdev::open(number).map_err(|error| format!("open: {error:?}"))?;
    let b = evdev::open(number).map_err(|error| format!("open: {error:?}"))?;
    let ea = a.evdev().ok_or("not an input device")?;
    let eb = b.evdev().ok_or("not an input device")?;
    let ioctl =
        |file: &evdev::EvdevFile, request: u32, argument: u64| file.ioctl(request, &[], argument);

    // Identity and capabilities.
    let (version, _) = ioctl(ea, EVIOCGVERSION, 0).map_err(|e| format!("{e:?}"))?;
    check!(version == 0x010001i32.to_le_bytes(), "version {version:?}");
    let (name, len) = ioctl(ea, ior(0x06, 64), 0).map_err(|e| format!("{e:?}"))?;
    check!(name == b"kestrel-selftest\0" && len == 17, "name {name:?}");
    let (name, _) = ioctl(ea, ior(0x06, 4), 0).map_err(|e| format!("{e:?}"))?;
    check!(name == b"kest", "a short buffer gets the start of the name");
    let (types, _) = ioctl(ea, ior(0x20, 8), 0).map_err(|e| format!("{e:?}"))?;
    check!(types[0] == 0b10_1011, "types {:#x}", types[0]);
    let (axes, _) = ioctl(ea, ior(0x20 + 3, 8), 0).map_err(|e| format!("{e:?}"))?;
    check!(axes[0] == 1, "axes {:#x}", axes[0]);
    let (keys, len) = ioctl(ea, ior(0x20 + 1, 96), 0).map_err(|e| format!("{e:?}"))?;
    check!(len == 96 && keys[14] == 1 << 4, "KEY_POWER is bit 116");
    check!(
        ioctl(ea, ior(0x08, 16), 0) == Err(Errno::ENOENT),
        "no unique ID"
    );

    // Nothing yet; then one frame, on the wall clock, for both clients.
    check!(
        read_all(&*a) == Err(Errno::EAGAIN),
        "a new client reads nothing"
    );
    device.report_key(KEY_POWER, 1);
    device.sync();
    let frame = read_all(&*a).map_err(|e| format!("{e:?}"))?;
    check!(
        events(&frame) == [(EV_KEY, KEY_POWER, 1), SYN],
        "{:?}",
        events(&frame)
    );
    let seconds = i64::from_le_bytes(frame[..8].try_into().unwrap_or([0; 8]));
    let now = kestrel_linux::process::wall_clock().as_secs() as i64;
    check!(
        (now - seconds).abs() <= 1,
        "event at {seconds}, wall clock {now}"
    );
    check!(
        events(&read_all(&*b).map_err(|e| format!("{e:?}"))?).len() == 2,
        "the second client missed the frame"
    );
    let (state, _) = ioctl(ea, ior(0x18, 96), 0).map_err(|e| format!("{e:?}"))?;
    check!(state[14] == 1 << 4, "EVIOCGKEY: the key is down");

    // Half a frame is not read.
    device.report_key(KEY_POWER, 0);
    check!(read_all(&*a) == Err(Errno::EAGAIN), "half a frame was read");
    device.sync();
    check!(
        events(&read_all(&*a).map_err(|e| format!("{e:?}"))?).len() == 2,
        "the frame was not read once whole"
    );
    read_all(&*b).map_err(|e| format!("{e:?}"))?;

    // A write injects events, which every client reads.
    let mut injected = Vec::new();
    injected.extend_from_slice(&event(EV_SW, SW_LID, 1));
    injected.extend_from_slice(&event(EV_SYN, SYN_REPORT, 0));
    check!(b.write(&injected) == Ok(2 * EVENT_SIZE), "write");
    check!(
        events(&read_all(&*a).map_err(|e| format!("{e:?}"))?) == [(EV_SW, SW_LID, 1), SYN],
        "the injected switch"
    );
    read_all(&*b).map_err(|e| format!("{e:?}"))?;

    // An axis: its range, its value as reported, and parameters set by
    // a program (a short struct leaves the resolution 0).
    let (info, len) =
        ioctl(ea, ior(0x40 + u32::from(ABS_X), 24), 0).map_err(|e| format!("{e:?}"))?;
    check!(
        len == 0 && AbsInfo::from_bytes(&info).maximum == 255,
        "EVIOCGABS {info:?}"
    );
    device.report_abs(ABS_X, 7);
    device.sync();
    check!(
        events(&read_all(&*a).map_err(|e| format!("{e:?}"))?) == [(EV_ABS, ABS_X, 7), SYN],
        "the axis"
    );
    read_all(&*b).map_err(|e| format!("{e:?}"))?;
    let set = AbsInfo {
        value: 7,
        maximum: 100,
        resolution: 9,
        ..AbsInfo::default()
    };
    let iow = 0x4000_0000 | 20 << 16 | u32::from(b'E') << 8 | (0xc0 + u32::from(ABS_X));
    check!(ea.ioctl(iow, &set.to_bytes()[..20], 0).is_ok(), "EVIOCSABS");
    check!(
        device.abs_info(ABS_X)
            == Some(AbsInfo {
                resolution: 0,
                ..set
            }),
        "EVIOCSABS set {:?}",
        device.abs_info(ABS_X)
    );

    // A grab keeps the events to one client.
    check!(ioctl(ea, EVIOCGRAB, 1).is_ok(), "grab");
    check!(
        ioctl(eb, EVIOCGRAB, 1) == Err(Errno::EBUSY),
        "a second grab"
    );
    device.report_switch(SW_LID, 0);
    device.sync();
    check!(
        read_all(&*b) == Err(Errno::EAGAIN),
        "the other client got a grabbed event"
    );
    check!(
        events(&read_all(&*a).map_err(|e| format!("{e:?}"))?).len() == 2,
        "the grabbing client missed the frame"
    );
    check!(
        ioctl(eb, EVIOCGRAB, 0) == Err(Errno::EINVAL),
        "ungrab by the other"
    );
    check!(ioctl(ea, EVIOCGRAB, 0).is_ok(), "ungrab");

    // An overflow drops what was not read and says so.
    for value in 0..128 {
        device.report_key(KEY_POWER, value % 2);
        device.sync();
    }
    let after = events(&read_all(&*b).map_err(|e| format!("{e:?}"))?);
    check!(
        after.first() == Some(&(EV_SYN, SYN_DROPPED, 0)),
        "no SYN_DROPPED: {:?}",
        after.first()
    );

    // The device goes: its clients are told.
    drop(registration);
    check!(
        read_all(&*a) == Err(Errno::ENODEV),
        "read after the device went"
    );
    check!(a.readiness().hangup, "no hangup after the device went");
    check!(
        ioctl(ea, EVIOCGVERSION, 0) == Err(Errno::ENODEV),
        "ioctl after the device went"
    );
    Ok(())
}

/// Two fingers on a touch screen of its own: each in its slot, as a program
/// that reads events and one that asks for the state see them.
pub fn fingers_reach_evdev() -> Result<(), String> {
    let mut dev = InputDev::new();
    let failed = |error| format!("{error:?}");
    dev.set_name(c"kestrel-touch").map_err(failed)?;
    dev.set_abs_params(ABS_MT_POSITION_X, 0, 1079, 0, 0);
    dev.set_abs_params(ABS_MT_POSITION_Y, 0, 2279, 0, 0);
    dev.mt_init_slots(10, mt::Flags::DIRECT).map_err(failed)?;
    let registration = dev.register().map_err(failed)?;
    let device = registration.device();
    let file = evdev::open(evdev::number(device).ok_or("no eventN")?)
        .map_err(|error| format!("open: {error:?}"))?;
    let evdev = file.evdev().ok_or("not an input device")?;
    let failed = |error: Errno| format!("{error:?}");

    let (properties, _) = evdev.ioctl(ior(0x09, 4), &[], 0).map_err(failed)?;
    check!(properties == [1 << 1, 0, 0, 0], "EVIOCGPROP {properties:?}");
    let frame = |fingers: &[(usize, i32, i32)]| {
        for slot in 0..10 {
            let finger = fingers.iter().find(|(at, ..)| *at == slot);
            device.mt_slot(slot);
            device.mt_report_slot_state(mt::MT_TOOL_FINGER, finger.is_some());
            if let Some((_, x, y)) = finger {
                device.report_abs(ABS_MT_POSITION_X, *x);
                device.report_abs(ABS_MT_POSITION_Y, *y);
            }
        }
        device.mt_sync_frame();
        device.sync();
    };
    let read = || read_all(&*file).map(|bytes| events(&bytes));
    let abs = |code, value| (EV_ABS, code, value);
    frame(&[(0, 10, 20), (4, 30, 40)]);
    let seen = read().map_err(failed)?;
    check!(
        seen == [
            abs(ABS_MT_TRACKING_ID, 0),
            abs(ABS_MT_POSITION_X, 10),
            abs(ABS_MT_POSITION_Y, 20),
            abs(ABS_MT_SLOT, 4),
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_X, 30),
            abs(ABS_MT_POSITION_Y, 40),
            (EV_KEY, BTN_TOUCH, 1),
            abs(ABS_X, 10),
            abs(ABS_Y, 20),
            SYN,
        ],
        "two fingers: {seen:?}"
    );
    // EVIOCGMTSLOTS, with room for five slots of the ten.
    let slots = |code: u16| {
        evdev
            .ioctl(ior(0x0a, 24), &u32::from(code).to_le_bytes(), 0)
            .map(|(bytes, _)| {
                let words = bytes.as_chunks::<4>().0.iter();
                words
                    .map(|word| i32::from_le_bytes(*word))
                    .collect::<Vec<_>>()
            })
    };
    let ids = slots(ABS_MT_TRACKING_ID).map_err(failed)?;
    check!(
        ids == [0x39, 0, -1, -1, -1, 1],
        "the slots' fingers: {ids:?}"
    );
    check!(slots(ABS_X) == Err(Errno::EINVAL), "ABS_X has no slots");
    // A frame that changes nothing is none.
    frame(&[(0, 10, 20), (4, 30, 40)]);
    check!(read() == Err(Errno::EAGAIN), "a frame without a change");
    frame(&[]);
    let seen = read().map_err(failed)?;
    check!(
        seen == [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, -1),
            abs(ABS_MT_SLOT, 4),
            abs(ABS_MT_TRACKING_ID, -1),
            (EV_KEY, BTN_TOUCH, 0),
            SYN,
        ],
        "both lifted: {seen:?}"
    );
    Ok(())
}

/// QEMU `virt`'s power button: a `gpio-keys` button on line 3 of the
/// PL061. `cargo xtask test` presses it (`system_powerdown`) when asked
/// with `KESTREL-POWERDOWN`; QEMU raises the line and drops it 100 ms
/// later, and a client of its `/dev/input/eventN` reads the press and the
/// release.
pub fn power_button_reaches_evdev() -> Result<(), String> {
    let pl061 = kernel::platform::BUS
        .devices()
        .into_iter()
        .find(|(_, node, _)| {
            node.as_ref()
                .is_some_and(|node| node.node().is_compatible("arm,pl061"))
        });
    let Some((name, _, driver)) = pl061 else {
        kestrel_core::kprintln!("        (no PL061 on this machine; not exercised)");
        return Ok(());
    };
    check!(driver == Some("pl061_gpio"), "{name:?} has no driver");
    let device = kernel::input::devices()
        .into_iter()
        .find(|device| device.name() == c"gpio-keys")
        .ok_or("no gpio-keys input device")?;
    check!(
        device
            .capabilities(EV_KEY)
            .is_some_and(|keys| keys.test(KEY_POWER)),
        "the power button sends no KEY_POWER"
    );
    if !super::tty::typist() {
        kestrel_core::kprintln!("        (nobody presses the power button; not exercised)");
        return Ok(());
    }
    let file = evdev::open(evdev::number(&device).ok_or("no eventN")?)
        .map_err(|error| format!("open: {error:?}"))?;
    kestrel_core::kprintln!("KESTREL-POWERDOWN");
    let mut seen = Vec::new();
    let start = kestrel_core::time::now();
    while seen.len() < 4 {
        match read_all(&*file) {
            Ok(frame) => seen.extend(events(&frame)),
            Err(Errno::EAGAIN) => {}
            Err(error) => return Err(format!("read: {error:?}")),
        }
        if kestrel_core::time::now() - start > core::time::Duration::from_secs(20) {
            return Err(format!("no press and release within 20 s: {seen:?}"));
        }
        kestrel_sched::sleep(core::time::Duration::from_millis(10));
    }
    check!(
        seen == [(EV_KEY, KEY_POWER, 1), SYN, (EV_KEY, KEY_POWER, 0), SYN],
        "read {seen:?}"
    );
    Ok(())
}

/// A held key repeats, in a program's queue, until it goes up; `EVIOCSREP`
/// says how fast.
pub fn held_keys_repeat() -> Result<(), String> {
    let mut dev = InputDev::new();
    dev.set_name(c"kestrel-selftest-repeat")
        .map_err(|error| format!("{error:?}"))?;
    dev.set_capability(EV_KEY, KEY_POWER);
    dev.enable_autorepeat();
    let registration = dev.register().map_err(|error| format!("{error:?}"))?;
    let device = registration.device();
    let opened = evdev::open(evdev::number(device).ok_or("no eventN")?)
        .map_err(|error| format!("open: {error:?}"))?;
    let file = opened.evdev().ok_or("not an input device")?;
    let get = || {
        file.ioctl(evdev::EVIOCGREP, &[], 0)
            .map(|(bytes, _)| bytes)
            .map_err(|error| format!("EVIOCGREP: {error:?}"))
    };
    let times = |delay: u32, period: u32| [delay.to_le_bytes(), period.to_le_bytes()].concat();
    check!(get()? == times(250, 33), "EVIOCGREP {:?}", get()?);
    file.ioctl(evdev::EVIOCSREP, &times(20, 10), 0)
        .map_err(|error| format!("EVIOCSREP: {error:?}"))?;
    check!(get()? == times(20, 10), "EVIOCSREP set {:?}", get()?);

    device.report_key(KEY_POWER, 1);
    device.sync();
    // A busy machine makes fewer than there is time for.
    let mut repeats = 0;
    let mut frames = Vec::new();
    for _ in 0..30 {
        kestrel_sched::sleep(core::time::Duration::from_millis(100));
        frames.extend(
            read_all(&*opened)
                .map(|bytes| events(&bytes))
                .unwrap_or_default(),
        );
        repeats = frames
            .iter()
            .filter(|event| **event == (EV_KEY, KEY_POWER, 2))
            .count();
        if repeats >= 3 {
            break;
        }
    }
    check!(repeats >= 3, "{repeats} repeats in 3 s: {frames:?}");
    device.report_key(KEY_POWER, 0);
    device.sync();
    frames.extend(
        read_all(&*opened)
            .map(|bytes| events(&bytes))
            .unwrap_or_default(),
    );
    check!(
        frames.ends_with(&[(EV_KEY, KEY_POWER, 0), SYN]),
        "the key's release is not last: {frames:?}"
    );
    kestrel_sched::sleep(core::time::Duration::from_millis(100));
    check!(
        read_all(&*opened) == Err(Errno::EAGAIN),
        "it repeats after its release"
    );
    Ok(())
}
