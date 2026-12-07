// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! GPIO, Linux's gpiolib: chips that drive and read lines, and the
//! descriptors their consumers hold.
//!
//! A chip's driver registers it with [`GpioChipOps`] for its device tree
//! node ([`add`]). Lines listed in the node's `gpio-reserved-ranges`, or
//! that the driver marks invalid, can never be requested. The node's
//! `gpio-ranges` tie lines to pins of a pin controller, which muxes a
//! pin to its GPIO function when its line is requested.
//!
//! A consumer gets a [`consumer::GpioDesc`] for a `<name>-gpios` property
//! of its node, with the polarity and drive the specifier gives, and
//! sets and reads logical values (active-low lines are inverted).
//! Descriptors free their line when dropped.

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::FwNode;
use crate::error::{EBUSY, EINVAL, EIO, ENOENT, ENOTSUPP, ENXIO, EPROBE_DEFER, Result};
use crate::str::{CStr, CString};
use crate::sync::SpinLock;

/// Which way a line goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Read.
    In,
    /// Driven.
    Out,
}

/// What a GPIO chip driver does, Linux's `struct gpio_chip` operations.
/// Values are raw (the line's level), not logical.
pub trait GpioChipOps: Send + Sync + 'static {
    /// Line `offset` is about to be used.
    fn request(&self, _offset: u32) -> Result {
        Ok(())
    }
    /// Line `offset` is no longer used.
    fn free(&self, _offset: u32) {}
    /// Which way line `offset` goes.
    fn get_direction(&self, offset: u32) -> Result<Direction>;
    /// Make line `offset` an input.
    fn direction_input(&self, offset: u32) -> Result;
    /// Drive line `offset` at `value`.
    fn direction_output(&self, offset: u32, value: bool) -> Result;
    /// Line `offset`'s level.
    fn get(&self, offset: u32) -> Result<bool>;
    /// Set line `offset`'s level.
    fn set(&self, offset: u32, value: bool) -> Result;
    /// Configure line `offset` (a `pinconf_generic` configuration).
    fn set_config(&self, _offset: u32, _config: u64) -> Result {
        Err(ENOTSUPP)
    }
    /// The interrupt of line `offset`, a virtual interrupt number.
    fn to_irq(&self, _offset: u32) -> Result<u32> {
        Err(ENXIO)
    }
    /// The line and flags a specifier's arguments (after the chip's
    /// phandle) name, Linux's `of_xlate`; by default the first is the
    /// line and the second the flags (`of_gpio_simple_xlate`).
    fn of_xlate(&self, args: &[u32]) -> Result<(u32, u32)> {
        match args {
            [offset, flags, ..] => Ok((*offset, *flags)),
            _ => Err(EINVAL),
        }
    }
}

/// A GPIO chip, Linux's `struct gpio_chip` without the operations.
pub struct GpioChip {
    /// Its name.
    pub label: CString,
    /// How many lines it has.
    pub ngpio: u32,
    /// Its device tree node, where consumers' specifiers point.
    pub node: FwNode,
    /// The lines the driver itself says are unusable (its
    /// `init_valid_mask`), in addition to `gpio-reserved-ranges`.
    pub invalid: Vec<u32>,
}

/// A line's flags, Linux's `GPIOD_FLAG_*`.
#[derive(Default)]
struct Line {
    /// The consumer's label, while requested.
    label: Option<CString>,
    active_low: bool,
    open_drain: bool,
    is_out: bool,
    used_as_irq: bool,
}

/// A range of lines tied to pins of a pin controller.
struct PinRange {
    pinctrl: FwNode,
    gpio_offset: u32,
    pin_offset: u32,
    npins: u32,
}

/// A registered chip, Linux's `struct gpio_device`.
pub struct GpioDevice {
    chip: GpioChip,
    ops: Arc<dyn GpioChipOps>,
    valid: Vec<bool>,
    lines: SpinLock<Vec<Line>>,
    ranges: SpinLock<Vec<PinRange>>,
}

/// The registered chips.
static GPIO_DEVICES: SpinLock<Vec<Arc<GpioDevice>>> = SpinLock::__new(Vec::new());

/// The lines of a chip of `ngpio` lines at `node` that its
/// `gpio-reserved-ranges` (start, count pairs) leave usable, Linux's
/// `gpiochip_apply_reserved_ranges`.
pub fn of_valid_mask(node: &FwNode, ngpio: u32) -> Vec<bool> {
    let mut valid = Vec::new();
    valid.resize(ngpio as usize, true);
    let ranges: Vec<u32> = node.node().cells("gpio-reserved-ranges").collect();
    if ranges.len().is_multiple_of(2) {
        for range in ranges.as_chunks::<2>().0 {
            let (start, count) = (range[0], range[1]);
            if start >= ngpio || start.saturating_add(count) > ngpio {
                continue;
            }
            for line in start..start + count {
                valid[line as usize] = false;
            }
        }
    }
    valid
}

impl GpioDevice {
    /// The chip.
    pub fn chip(&self) -> &GpioChip {
        &self.chip
    }

    /// Whether line `offset` may be used, Linux's
    /// `gpiochip_line_is_valid`.
    pub fn line_is_valid(&self, offset: u32) -> bool {
        self.valid.get(offset as usize).copied().unwrap_or(false)
    }

    /// Line `offset`'s level, read without requesting the line, so that
    /// its pin keeps whatever function it is muxed to: Linux's
    /// `gpiod_get_raw_value` on `gpio_device_get_desc`, as its debugfs
    /// does to show the lines nobody holds.
    pub fn get_raw_value(&self, offset: u32) -> Result<bool> {
        if !self.line_is_valid(offset) {
            return Err(EINVAL);
        }
        self.ops.get(offset)
    }

    /// The pin of line `offset`, if it is tied to one.
    fn pin_of(&self, offset: u32) -> Option<(FwNode, u32)> {
        self.ranges.lock().iter().find_map(|range| {
            (range.gpio_offset..range.gpio_offset + range.npins)
                .contains(&offset)
                .then(|| {
                    (
                        range.pinctrl.clone(),
                        range.pin_offset + offset - range.gpio_offset,
                    )
                })
        })
    }

    /// Mark line `offset` as the source of an interrupt, which keeps it
    /// an input, Linux's `gpiochip_lock_as_irq`.
    pub fn lock_as_irq(&self, offset: u32) -> Result {
        if !self.line_is_valid(offset) {
            return Err(EINVAL);
        }
        // The chip may know the direction better than our flags.
        if let Ok(direction) = self.ops.get_direction(offset) {
            self.lines.lock()[offset as usize].is_out = direction == Direction::Out;
        }
        let mut lines = self.lines.lock();
        let line = &mut lines[offset as usize];
        if line.is_out {
            crate::pr_err!(
                "{}: tried to flag a GPIO set as output for IRQ\n",
                self.chip.label
            );
            return Err(EIO);
        }
        line.used_as_irq = true;
        Ok(())
    }

    /// Release what [`lock_as_irq`](GpioDevice::lock_as_irq) took.
    pub fn unlock_as_irq(&self, offset: u32) {
        if let Some(line) = self.lines.lock().get_mut(offset as usize) {
            line.used_as_irq = false;
        }
    }

    /// `gpiod_request_commit`.
    fn request(&self, offset: u32, label: &CStr) -> Result {
        if !self.line_is_valid(offset) {
            return Err(EINVAL);
        }
        {
            let mut lines = self.lines.lock();
            let line = &mut lines[offset as usize];
            if line.label.is_some() {
                return Err(EBUSY);
            }
            line.label = Some(crate::str::CStrExt::to_cstring(label)?);
        }
        // `gpiochip_generic_request`: the pin becomes a GPIO.
        let result = match self.pin_of(offset) {
            Some((pinctrl, pin)) => crate::pinctrl::gpio_request(&pinctrl, pin, label),
            None => Ok(()),
        }
        .and_then(|()| {
            self.ops.request(offset).inspect_err(|_| {
                if let Some((pinctrl, pin)) = self.pin_of(offset) {
                    crate::pinctrl::gpio_free(&pinctrl, pin);
                }
            })
        });
        match result {
            Ok(()) => {
                if let Ok(direction) = self.ops.get_direction(offset) {
                    self.lines.lock()[offset as usize].is_out = direction == Direction::Out;
                }
                Ok(())
            }
            Err(error) => {
                self.lines.lock()[offset as usize].label = None;
                Err(error)
            }
        }
    }

    /// `gpiod_free_commit`.
    fn free(&self, offset: u32) {
        self.ops.free(offset);
        if let Some((pinctrl, pin)) = self.pin_of(offset) {
            crate::pinctrl::gpio_free(&pinctrl, pin);
        }
        let mut lines = self.lines.lock();
        let line = &mut lines[offset as usize];
        line.label = None;
        line.active_low = false;
        line.open_drain = false;
    }
}

/// A registered chip; removed when dropped.
pub struct Registration {
    gdev: Arc<GpioDevice>,
}

impl Registration {
    /// The registered chip.
    pub fn device(&self) -> &Arc<GpioDevice> {
        &self.gdev
    }

    /// Tie lines `gpio_offset..gpio_offset + npins` to pins from
    /// `pin_offset` of the controller of `pinctrl`, Linux's
    /// `gpiochip_add_pin_range`, for chips whose node has no
    /// `gpio-ranges`.
    pub fn add_pin_range(&self, pinctrl: &FwNode, gpio_offset: u32, pin_offset: u32, npins: u32) {
        self.gdev.ranges.lock().push(PinRange {
            pinctrl: pinctrl.clone(),
            gpio_offset,
            pin_offset,
            npins,
        });
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        GPIO_DEVICES
            .lock()
            .retain(|gdev| !Arc::ptr_eq(gdev, &self.gdev));
    }
}

/// Register `chip`, Linux's `gpiochip_add_data`: its valid lines and the
/// pin ranges its node's `gpio-ranges` give.
pub fn add(chip: GpioChip, ops: Arc<dyn GpioChipOps>) -> Result<Registration> {
    let mut valid = of_valid_mask(&chip.node, chip.ngpio);
    for &offset in &chip.invalid {
        if let Some(line) = valid.get_mut(offset as usize) {
            *line = false;
        }
    }
    let mut ranges = Vec::new();
    // `of_gpiochip_add_pin_range`: <&pinctrl gpio-offset pin-offset count>.
    let cells: Vec<u32> = chip.node.node().cells("gpio-ranges").collect();
    for range in cells.as_chunks::<4>().0 {
        let pinctrl =
            crate::device::property::find_phandle(chip.node.tree(), range[0]).ok_or(EINVAL)?;
        ranges.push(PinRange {
            pinctrl,
            gpio_offset: range[1],
            pin_offset: range[2],
            npins: range[3],
        });
    }
    let mut lines = Vec::new();
    lines.resize_with(chip.ngpio as usize, Line::default);
    let gdev = Arc::new(GpioDevice {
        chip,
        ops,
        valid,
        lines: SpinLock::__new(lines),
        ranges: SpinLock::__new(ranges),
    });
    let mut gdevs = GPIO_DEVICES.lock();
    if gdevs
        .iter()
        .any(|other| other.chip.node.path() == gdev.chip.node.path())
    {
        return Err(EBUSY);
    }
    gdevs.push(gdev.clone());
    Ok(Registration { gdev })
}

/// The registered chip at `node`, Linux's `gpio_device_find_by_fwnode`.
pub fn gpio_device_find_by_fwnode(node: &FwNode) -> Option<Arc<GpioDevice>> {
    find_chip(node)
}

fn find_chip(node: &FwNode) -> Option<Arc<GpioDevice>> {
    GPIO_DEVICES
        .lock()
        .iter()
        .find(|gdev| gdev.chip.node.path() == node.path())
        .cloned()
}

/// GPIO consumers, Linux's `gpio/consumer.h`.
pub mod consumer {
    use super::*;

    /// How a line starts, Linux's `enum gpiod_flags` (values are
    /// logical).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum GpiodFlags {
        /// As it is.
        Asis,
        /// An input.
        In,
        /// An output, inactive.
        OutLow,
        /// An output, active.
        OutHigh,
        /// An open-drain output, inactive.
        OutLowOpenDrain,
        /// An open-drain output, active.
        OutHighOpenDrain,
    }

    // include/dt-bindings/gpio/gpio.h
    const GPIO_ACTIVE_LOW: u32 = 1;
    const GPIO_SINGLE_ENDED: u32 = 2;
    const GPIO_LINE_OPEN_DRAIN: u32 = 4;

    /// A requested line, Linux's `struct gpio_desc`; freed when dropped.
    pub struct GpioDesc {
        gdev: Arc<GpioDevice>,
        offset: u32,
    }

    /// The `index`th line of property `<con_id>-gpios` (or `-gpio`;
    /// `gpios`/`gpio` without a `con_id`) of `node`, with its flags:
    /// Linux's `of_find_gpio` and `of_get_named_gpiod_flags`.
    fn of_find_gpio(
        node: &FwNode,
        con_id: Option<&CStr>,
        index: usize,
    ) -> Result<(Arc<GpioDevice>, u32, u32)> {
        let names: [Option<rust_alloc::string::String>; 2] = match con_id {
            Some(con_id) => {
                let con_id = con_id.to_str().map_err(|_| EINVAL)?;
                [
                    Some(rust_alloc::format!("{con_id}-gpios")),
                    Some(rust_alloc::format!("{con_id}-gpio")),
                ]
            }
            None => [Some("gpios".into()), Some("gpio".into())],
        };
        for name in names.iter().flatten() {
            let Some(cells) = node.node().property(name) else {
                continue;
            };
            let cells: Vec<u32> = cells
                .as_chunks::<4>()
                .0
                .iter()
                .map(|cell| u32::from_be_bytes([cell[0], cell[1], cell[2], cell[3]]))
                .collect();
            // Walk the entries: <&chip args...>, each chip saying how many
            // arguments it takes.
            let mut at = 0;
            let mut entry = 0;
            while at < cells.len() {
                let chip_node =
                    crate::device::property::find_phandle(node.tree(), cells[at]).ok_or(EINVAL)?;
                let count = chip_node.node().u32("#gpio-cells").unwrap_or(2) as usize;
                let args = cells.get(at + 1..at + 1 + count).ok_or(EINVAL)?;
                if entry == index {
                    let gdev = find_chip(&chip_node).ok_or(EPROBE_DEFER)?;
                    let (offset, mut flags) = gdev.ops.of_xlate(args)?;
                    if offset >= gdev.chip.ngpio {
                        return Err(EINVAL);
                    }
                    flags_quirks(node, name, &mut flags);
                    return Ok((gdev, offset, flags));
                }
                entry += 1;
                at += 1 + count;
            }
            return Err(ENOENT);
        }
        Err(ENOENT)
    }

    /// `of_gpio_flags_quirks` for regulators: their `enable-active-high`
    /// alone says the polarity, whatever the specifier's flags.
    fn flags_quirks(node: &FwNode, property: &str, flags: &mut u32) {
        let regulator = node.node().is_compatible("regulator-fixed")
            || node.node().is_compatible("reg-fixed-voltage");
        if regulator && (property == "gpio" || property == "gpios") {
            if node.property_read_bool(c"enable-active-high") {
                *flags &= !GPIO_ACTIVE_LOW;
            } else {
                *flags |= GPIO_ACTIVE_LOW;
            }
        }
        if node.node().is_compatible("reg-fixed-voltage")
            && node.property_read_bool(c"gpio-open-drain")
        {
            *flags |= GPIO_SINGLE_ENDED | GPIO_LINE_OPEN_DRAIN;
        }
    }

    impl GpioDesc {
        /// The `index`th GPIO `con_id` of `node`, requested for `label`
        /// and set up as `flags` say: Linux's `fwnode_gpiod_get_index`.
        /// `EPROBE_DEFER` while its chip is not registered, `ENOENT` if
        /// the node names none.
        pub fn fwnode_get_index(
            node: &FwNode,
            con_id: Option<&CStr>,
            index: usize,
            flags: GpiodFlags,
            label: &CStr,
        ) -> Result<GpioDesc> {
            let (gdev, offset, dt_flags) = of_find_gpio(node, con_id, index)?;
            gdev.request(offset, label)?;
            {
                let mut lines = gdev.lines.lock();
                let line = &mut lines[offset as usize];
                line.active_low = dt_flags & GPIO_ACTIVE_LOW != 0;
                line.open_drain =
                    dt_flags & GPIO_SINGLE_ENDED != 0 && dt_flags & GPIO_LINE_OPEN_DRAIN != 0;
            }
            let desc = GpioDesc { gdev, offset };
            // `gpiod_configure_flags`.
            match flags {
                GpiodFlags::Asis => {}
                GpiodFlags::In => desc.direction_input()?,
                GpiodFlags::OutLow | GpiodFlags::OutHigh => {
                    desc.direction_output(flags == GpiodFlags::OutHigh)?
                }
                GpiodFlags::OutLowOpenDrain | GpiodFlags::OutHighOpenDrain => {
                    desc.gdev.lines.lock()[offset as usize].open_drain = true;
                    desc.direction_output(flags == GpiodFlags::OutHighOpenDrain)?
                }
            }
            Ok(desc)
        }

        /// GPIO `con_id` of device `dev`, Linux's `gpiod_get`.
        pub fn get(
            dev: &crate::device::Device,
            con_id: Option<&CStr>,
            flags: GpiodFlags,
        ) -> Result<GpioDesc> {
            let node = dev.fwnode().ok_or(ENOENT)?;
            GpioDesc::fwnode_get_index(node, con_id, 0, flags, con_id.unwrap_or(dev.name()))
        }

        /// GPIO `con_id` of device `dev`, if it has one, Linux's
        /// `gpiod_get_optional`.
        pub fn get_optional(
            dev: &crate::device::Device,
            con_id: Option<&CStr>,
            flags: GpiodFlags,
        ) -> Result<Option<GpioDesc>> {
            match GpioDesc::get(dev, con_id, flags) {
                Ok(desc) => Ok(Some(desc)),
                Err(error) if error == ENOENT => Ok(None),
                Err(error) => Err(error),
            }
        }

        fn active_low(&self) -> bool {
            self.gdev.lines.lock()[self.offset as usize].active_low
        }

        /// Whether the line is active low.
        pub fn is_active_low(&self) -> bool {
            self.active_low()
        }

        /// Make the line an input.
        pub fn direction_input(&self) -> Result {
            self.gdev.ops.direction_input(self.offset)?;
            self.gdev.lines.lock()[self.offset as usize].is_out = false;
            Ok(())
        }

        /// Drive the line at logical `value`, Linux's
        /// `gpiod_direction_output`.
        pub fn direction_output(&self, value: bool) -> Result {
            let (active_low, open_drain, irq) = {
                let lines = self.gdev.lines.lock();
                let line = &lines[self.offset as usize];
                (line.active_low, line.open_drain, line.used_as_irq)
            };
            // GPIOs used for IRQs shall not be set as output.
            if irq {
                crate::pr_err!(
                    "{}: tried to set a GPIO tied to an IRQ as output\n",
                    self.gdev.chip.label
                );
                return Err(EIO);
            }
            self.direction_output_raw(value != active_low, open_drain)
        }

        fn direction_output_raw(&self, value: bool, open_drain: bool) -> Result {
            if open_drain {
                // First see if we can enable open drain in hardware.
                let config = crate::pinctrl::pinconf_generic::packed(
                    crate::pinctrl::pinconf_generic::PIN_CONFIG_DRIVE_OPEN_DRAIN,
                    0,
                );
                if self.gdev.ops.set_config(self.offset, config).is_err() && value {
                    // Emulate open drain by not actively driving the line
                    // high.
                    return self.direction_input();
                }
            }
            self.gdev.ops.direction_output(self.offset, value)?;
            self.gdev.lines.lock()[self.offset as usize].is_out = true;
            Ok(())
        }

        /// Set the line to logical `value`, Linux's `gpiod_set_value`.
        pub fn set_value(&self, value: bool) -> Result {
            let raw = value != self.active_low();
            let open_drain = self.gdev.lines.lock()[self.offset as usize].open_drain;
            if open_drain {
                return self.direction_output_raw(raw, true);
            }
            self.gdev.ops.set(self.offset, raw)
        }

        /// The line's logical value, Linux's `gpiod_get_value`.
        pub fn get_value(&self) -> Result<bool> {
            Ok(self.gdev.ops.get(self.offset)? != self.active_low())
        }

        /// The line's interrupt, a virtual interrupt number to request,
        /// Linux's `gpiod_to_irq`.
        pub fn to_irq(&self) -> Result<u32> {
            self.gdev.ops.to_irq(self.offset)
        }
    }

    impl Drop for GpioDesc {
        fn drop(&mut self) {
            self.gdev.free(self.offset);
        }
    }
}

#[cfg(test)]
mod tests;
