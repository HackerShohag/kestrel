// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Charging the battery, with somebody looking after it.
//!
//! The boot loader leaves the charger with a charging current of nothing.
//! Linux sets one when it starts and leaves the rest to the charger, whose
//! temperature protection stops it when the battery is too cold or too
//! hot. On the OnePlus 6 that protection is on, but blind: nothing
//! measures the battery's temperature for it, and it always sees 25 °C.
//! OnePlus's own driver therefore watches the temperature the fuel gauge
//! measures, and so does this.
//!
//! Every [`PERIOD`] the battery is looked at. Only while it is there, its
//! temperature and voltage are in range and the charger has nothing to
//! complain about, it is charged with [`CURRENT_UA`]; anything else,
//! a gauge that does not answer included, sets the current to nothing. If
//! nobody looks any more, because the kernel hangs, the charger's own
//! watchdog stops the charging after 24 s.
//!
//! While it charges, up to [`WALL_INPUT_UA`] are taken from a wall charger,
//! which feeds the phone as well. From any other USB port it takes what the
//! boot loader set, and the voltage it charges to stays as set there too.

use alloc::sync::{Arc, Weak};

use kernel::device::property::{FwNode, NArgs};
use kernel::power_supply::{self, Health, Property, Value};
use kernel::prelude::*;
use kernel::reboot::{self, NotifierRegistration, RebootNotifier};
use kernel::sync::Mutex;
use kernel::time::Delta;
use kernel::workqueue::Work;

use super::{Charger, WALL_INPUT, Watchdog};

/// The charging current: a fifth of the OnePlus 6's battery an hour.
pub const CURRENT_UA: i32 = 500_000;

/// What is taken from a wall charger at most, as in Linux (`DCP_CURRENT_UA`).
pub const WALL_INPUT_UA: i32 = 1_500_000;

/// How often the battery is looked at. The watchdog waits for several.
pub const PERIOD: Delta = Delta::from_secs(5);

/// Tenths of a degree Celsius between which the battery is charged. The
/// charger's own protection would reduce the current outside of them.
const TEMP_MIN: i32 = 100;
const TEMP_MAX: i32 = 450;
/// How far inside these it has to be to start again.
const TEMP_HYSTERESIS: i32 = 20;

/// Below this a lithium battery may be damaged, and needs more care than
/// it gets here.
const VOLTAGE_MIN_UV: i32 = 3_000_000;
/// The gauge may read a little more than the voltage charged to.
const VOLTAGE_MARGIN_UV: i32 = 50_000;

/// What the device tree says a battery takes.
#[derive(Clone, Copy)]
pub(super) struct Design {
    current_max_ua: i32,
    voltage_max_uv: i32,
}

/// The battery `monitored-battery` of the charger's node names
/// (`power_supply_get_battery_info`).
pub(super) fn design(node: &FwNode) -> Option<Design> {
    let battery = node
        .property_get_reference_args(c"monitored-battery", NArgs::N(0), 0)
        .ok()?;
    let read = |name| {
        battery
            .fwnode()
            .property_read::<u32>(name)
            .optional()
            .and_then(|value| i32::try_from(value).ok())
    };
    Some(Design {
        current_max_ua: read(c"constant-charge-current-max-microamp")?,
        voltage_max_uv: read(c"voltage-max-design-microvolt")?,
    })
}

/// Why the battery is not charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The device tree does not say what the battery takes, or it takes
    /// less than it would get.
    UnknownBattery,
    /// The boot loader's voltage is more than the battery takes.
    ChargingVoltage,
    /// No fuel gauge, or it does not answer.
    NoGauge,
    TooCold,
    TooHot,
    Voltage,
    /// The charger is switched off, as its watchdog leaves it.
    Disabled,
    /// The charger reports the battery as anything but good.
    Charger,
    /// The charger does not take what it is told.
    Error(Error),
}

#[derive(Default)]
struct State {
    /// The watchdog before it was armed; `None` if it is not.
    watchdog: Option<Watchdog>,
    charging: bool,
    /// The boot loader's input limit, while there is a higher one.
    input: Option<u8>,
    /// The last thing that was logged.
    said: Option<Result<(), Refusal>>,
    /// It is over.
    stopped: bool,
}

struct Guard {
    charger: Arc<Charger>,
    design: Option<Design>,
    state: Mutex<State>,
    work: Work,
}

impl Guard {
    /// Whether the battery may be charged now.
    fn check(&self, charging: bool) -> Result<(), Refusal> {
        let design = self
            .design
            .filter(|design| design.current_max_ua >= CURRENT_UA)
            .ok_or(Refusal::UnknownBattery)?;
        let float = self.charger.float_voltage().map_err(Refusal::Error)?;
        if float > design.voltage_max_uv {
            return Err(Refusal::ChargingVoltage);
        }

        let battery = power_supply::battery().ok_or(Refusal::NoGauge)?;
        let read = |property| match power_supply::get_property(&battery, property) {
            Ok(Value::Int(value)) => Ok(value),
            _ => Err(Refusal::NoGauge),
        };
        if read(Property::Present)? != 1 {
            return Err(Refusal::NoGauge);
        }
        let inside = if charging { 0 } else { TEMP_HYSTERESIS };
        let temperature = read(Property::Temp)?;
        if temperature < TEMP_MIN + inside {
            return Err(Refusal::TooCold);
        }
        if temperature > TEMP_MAX - inside {
            return Err(Refusal::TooHot);
        }
        if !(VOLTAGE_MIN_UV..=float + VOLTAGE_MARGIN_UV).contains(&read(Property::VoltageNow)?) {
            return Err(Refusal::Voltage);
        }
        if self.charger.disabled().map_err(Refusal::Error)? {
            return Err(Refusal::Disabled);
        }
        match self.charger.health() {
            Ok(Health::Good) => Ok(()),
            Ok(_) => Err(Refusal::Charger),
            Err(error) => Err(Refusal::Error(error)),
        }
    }

    /// Look at the battery and act on it. The watchdog is armed before
    /// there is a current, and petted only after a look.
    fn look(&self) {
        let mut state = self.state.lock();
        if state.stopped {
            return;
        }
        let mut verdict = self.check(state.charging);
        if verdict.is_ok() {
            verdict = self.charge(&mut state).map_err(Refusal::Error);
        }
        if verdict.is_err() {
            self.refrain(&mut state);
        }
        self.choose_input(&mut state, verdict.is_ok());
        if state.said != Some(verdict) {
            state.said = Some(verdict);
            match verdict {
                Ok(()) => kernel::pr_info!("charging with up to {} mA\n", CURRENT_UA / 1000),
                Err(refusal) => kernel::pr_warn!("not charging: {:?}\n", refusal),
            }
        }
        drop(state);
        self.work.schedule_after(PERIOD);
    }

    fn charge(&self, state: &mut State) -> Result {
        let registers = &self.charger.registers;
        match state.watchdog {
            None => state.watchdog = Some(registers.arm_watchdog()?),
            Some(_) => registers.pet_watchdog()?,
        }
        if !state.charging {
            // Also if it fails: the value may be there all the same.
            state.charging = true;
            registers.allow_current()?;
        }
        Ok(())
    }

    /// Take more from a wall charger while the battery is `charged`, and
    /// what the boot loader set at all other times. What fails is tried
    /// again at the next look.
    fn choose_input(&self, state: &mut State, charged: bool) {
        let registers = &self.charger.registers;
        if charged && self.charger.on_wall_charger().unwrap_or(false) {
            if state.input.is_some() {
                return;
            }
            let Ok(before) = registers.input_limit() else {
                return;
            };
            if before >= WALL_INPUT {
                return;
            }
            // Also if it fails: the value may be there all the same.
            state.input = Some(before);
            match registers.raise_input_limit() {
                Ok(()) => {
                    kernel::pr_info!("a wall charger: up to {} mA\n", WALL_INPUT_UA / 1000);
                    return;
                }
                Err(error) => kernel::pr_warn!("the input limit stays: {:?}\n", error),
            }
        }
        if let Some(before) = state.input {
            match registers.restore_input_limit(before) {
                Ok(()) => {
                    state.input = None;
                    kernel::pr_info!("up to {} mA from USB again\n", i32::from(before) * 25);
                }
                Err(error) => {
                    kernel::pr_err!("the input limit does not go down: {:?}\n", error);
                }
            }
        }
    }

    /// Stop the current, then the watchdog, which has nothing to watch
    /// then. What fails is tried again at the next look; until then the
    /// watchdog is not petted.
    fn refrain(&self, state: &mut State) {
        let registers = &self.charger.registers;
        // The boot loader may have left a current as well.
        if state.charging || registers.current_allowed() {
            if let Err(error) = registers.stop_current() {
                kernel::pr_err!("the charging current does not stop: {:?}\n", error);
                return;
            }
            state.charging = false;
        }
        if let Some(before) = state.watchdog
            && registers.restore_watchdog(before).is_ok()
        {
            state.watchdog = None;
        }
    }

    /// Leave the charger as the boot loader did.
    fn stop(&self) {
        let mut state = self.state.lock();
        state.stopped = true;
        self.choose_input(&mut state, false);
        self.refrain(&mut state);
    }
}

/// The machine goes down, and nobody looks after the battery any more.
struct GoingDown(Weak<Guard>);

impl RebootNotifier for GoingDown {
    fn notify(&self, _action: u64, _cmd: Option<&str>) {
        if let Some(guard) = self.0.upgrade() {
            guard.stop();
        }
    }
}

/// The battery is looked after, and charged if that is safe. Dropping it
/// stops the charging.
pub(super) struct Charging {
    guard: Arc<Guard>,
    _notifier: NotifierRegistration,
}

impl Charging {
    pub(super) fn start(charger: Arc<Charger>, design: Option<Design>) -> Charging {
        let guard = Arc::new_cyclic(|guard: &Weak<Guard>| {
            let looking = guard.clone();
            Guard {
                charger,
                design,
                state: Mutex::__new(State::default()),
                work: Work::new(move || {
                    if let Some(guard) = looking.upgrade() {
                        guard.look();
                    }
                }),
            }
        });
        let notifier =
            reboot::register_reboot_notifier(Arc::new(GoingDown(Arc::downgrade(&guard))));
        // The fuel gauge's driver may start after this one.
        guard.work.schedule_after(PERIOD);
        Charging {
            guard,
            _notifier: notifier,
        }
    }
}

impl Drop for Charging {
    fn drop(&mut self) {
        self.guard.work.disable_sync();
        self.guard.stop();
    }
}
