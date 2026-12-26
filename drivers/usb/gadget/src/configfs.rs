// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2012 Samsung Electronics Co., Ltd.
// Author: Andrzej Pietrasiewicz <andrzejtp2010@gmail.com>
// Copyright (C) 2012 Sebastian Andrzej Siewior <bigeasy@linutronix.de>

// Translated in part from Linux 7.3.5's drivers/usb/gadget/configfs.c,
// function/u_ether_configfs.h and the configfs parts of
// function/f_acm.c and function/f_ncm.c.

//! Gadgets that user space makes, in `usb_gadget` of configfs, as on Linux:
//!
//! ```text
//! mkdir g1; cd g1                       a device
//! echo 0x1d6b > idVendor                its descriptor
//! mkdir strings/0x409                   its strings in US English
//! echo Kestrel > strings/0x409/manufacturer
//! mkdir functions/ncm.usb0              a function and its name
//! mkdir configs/c.1                     a configuration, number 1
//! ln -s functions/ncm.usb0 configs/c.1  which has the function
//! ls /sys/class/udc > UDC               show it to the host
//! ```
//!
//! An empty line in `UDC` takes the device from the host, and so does
//! removing a function from a configuration.
//!
//! The functions are `acm` and `ncm`. What the host sees is what the files
//! say when `UDC` is written; Linux shows a change of the device's numbers
//! after that too, once the host asks again. Left out: Microsoft's OS
//! descriptors (`os_desc`), WebUSB (`webusb`), and strings of a language
//! besides the device's three.

use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::fmt::Write;

use kernel::configfs::{
    AttributeOperations, DefaultGroup, Group, GroupOperations, LinkOperations, Subsystem,
};
use kernel::configfs_attrs;
use kernel::error::code::*;
use kernel::net::{ETH_ALEN, eth_random_addr, is_valid_ether_addr};
use kernel::page::PAGE_SIZE;
use kernel::prelude::*;
use kernel::sync::{ArcBorrow, Mutex};
use kernel::usb::ch9::*;
use kernel::usb::gadget::DriverRegistration;

use crate::composite::{
    self, CompositeDriver, Config, DeviceStrings, Function, Functions, MAX_STRING_LEN, Text,
    VBUS_DRAW,
};
use crate::f_acm::{Acm, USB_CDC_ACM_PROTO_AT_V25TER};
use crate::f_ncm::{self, MAX_DATAGRAM_SIZE, Ncm};
use crate::u_ether::Ether;
use crate::u_serial::{self, Line};

/// The longest name of a function or a configuration, and a byte.
const MAX_NAME_LEN: usize = 40;
/// In how many languages a string can be.
const MAX_USB_STRING_LANGS: usize = 2;
/// The longest name of a network interface, and a byte.
const IFNAMSIZ: usize = 16;
/// `get_default_bcdDevice`: the version of the Linux this is translated
/// from.
const DEFAULT_BCD_DEVICE: u16 = 0x0703;

type Page = [u8; PAGE_SIZE];

/// What an attribute shows.
fn show(page: &mut Page, text: core::fmt::Arguments<'_>) -> Result<usize> {
    let mut out = String::new();
    out.write_fmt(text).map_err(|_| EINVAL)?;
    let bytes = out.as_bytes().get(..PAGE_SIZE).unwrap_or(out.as_bytes());
    page[..bytes.len()].copy_from_slice(bytes);
    Ok(bytes.len())
}

/// Linux's `kstrtoull` with base 0, for numbers up to `max`.
fn number(text: &[u8], max: u32) -> Result<u32> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let text = text.strip_prefix(b"+").unwrap_or(text);
    let (digits, radix) = match text {
        [b'0', b'x' | b'X', rest @ ..] => (rest, 16),
        [b'0', rest @ ..] if !rest.is_empty() => (rest, 8),
        _ => (text, 10),
    };
    if digits.is_empty() {
        return Err(EINVAL);
    }
    let mut value = 0u64;
    for byte in digits {
        let digit = char::from(*byte).to_digit(radix).ok_or(EINVAL)?;
        value = value
            .saturating_mul(radix.into())
            .saturating_add(digit.into());
    }
    match u32::try_from(value) {
        Ok(value) if value <= max => Ok(value),
        _ => Err(ERANGE),
    }
}

fn number_u8(text: &[u8]) -> Result<u8> {
    Ok(number(text, 0xff)? as u8)
}

fn number_u16(text: &[u8]) -> Result<u16> {
    Ok(number(text, 0xffff)? as u16)
}

/// A version in binary coded decimal (`is_valid_bcd`).
fn bcd(text: &[u8]) -> Result<u16> {
    let value = number_u16(text)?;
    let digits = [0, 4, 8, 12].map(|shift| value >> shift & 0xf);
    if digits.iter().any(|digit| *digit > 9) {
        return Err(EINVAL);
    }
    Ok(value)
}

/// What was written, as text without the end of its line.
fn line(text: &[u8]) -> Result<&str> {
    let text = core::str::from_utf8(text).map_err(|_| EINVAL)?;
    Ok(text.strip_suffix('\n').unwrap_or(text))
}

/// `usb_string_copy`.
fn string(text: &[u8]) -> Result<String> {
    if text.len() > MAX_STRING_LEN {
        return Err(EOVERFLOW);
    }
    if text.is_empty() {
        return Err(EINVAL);
    }
    Ok(line(text)?.into())
}

/// `check_user_usb_string`: a directory of strings is named by the number
/// of its language.
fn language(name: &CStr) -> Result<u16> {
    let language = number_u16(name.to_bytes())?;
    let (primary, sub) = (language & 0x3ff, language >> 10);
    if matches!(primary, 0 | 0x62..=0xfe | 0x100..) || sub == 0 {
        return Err(EINVAL);
    }
    Ok(language)
}

/// The two parts of `name` around its first dot.
fn halves(name: &CStr) -> Result<(&str, &str)> {
    let name = name.to_str().map_err(|_| EINVAL)?;
    if name.len() >= MAX_NAME_LEN {
        return Err(ENAMETOOLONG);
    }
    name.split_once('.').ok_or(EINVAL)
}

/// The device's three strings in one language.
#[derive(Clone, Default)]
struct Language {
    language: u16,
    /// The manufacturer, the product and the serial number.
    texts: [String; 3],
}

/// A configuration, Linux's `struct config_usb_cfg`.
struct Configuration {
    label: String,
    value: u8,
    attributes: u8,
    max_power: u16,
    strings: Vec<(u16, String)>,
    functions: Vec<Arc<Instance>>,
}

/// What the files of a gadget say.
struct Settings {
    desc: DeviceDescriptor,
    bcd_usb: u16,
    max_packet_size: u8,
    /// The name of a speed and what it means here.
    max_speed: (&'static str, Speed),
    languages: Vec<Language>,
    /// In the order they were made, by their numbers.
    configurations: Vec<Configuration>,
}

/// A device on a controller.
struct Bound {
    udc: String,
    _registration: DriverRegistration,
}

/// A gadget, Linux's `struct gadget_info`. The lock of `bound` is taken
/// before that of `settings`.
struct GadgetInfo {
    name: String,
    bound: Mutex<Option<Bound>>,
    settings: Mutex<Settings>,
}

impl GadgetInfo {
    fn configuration<T>(
        &self,
        value: u8,
        change: impl FnOnce(&mut Configuration) -> T,
    ) -> Result<T> {
        let mut settings = self.settings.lock();
        let mut all = settings.configurations.iter_mut();
        let found = all.find(|configuration| configuration.value == value);
        found.map(change).ok_or(ENODEV)
    }

    /// The device as the files describe it now.
    fn device(&self) -> Result<Device> {
        let settings = self.settings.lock();
        let mut configurations = Vec::new();
        if settings.configurations.is_empty() {
            pr_err!("Need at least one configuration in {}.\n", self.name);
            return Err(EINVAL);
        }
        for configuration in &settings.configurations {
            if configuration.functions.is_empty() {
                pr_err!(
                    "Config {}/{} of {} needs at least one function.\n",
                    configuration.label,
                    configuration.value,
                    self.name
                );
                return Err(EINVAL);
            }
            let functions = configuration
                .functions
                .iter()
                .map(|instance| instance.function())
                .collect::<Result<Functions>>()?;
            let config = Config {
                text: Text::new(configuration.strings.clone()),
                value: configuration.value,
                attributes: configuration.attributes,
                max_power: configuration.max_power,
            };
            configurations.push((config, functions));
        }
        let text = |index: usize| {
            let known = settings.languages.iter();
            let known = known.filter(|language| !language.texts[index].is_empty());
            Text::new(
                known
                    .map(|l| (l.language, l.texts[index].clone()))
                    .collect(),
            )
        };
        Ok(Device {
            name: self.name.clone(),
            desc: settings.desc,
            strings: DeviceStrings {
                manufacturer: Some(text(0)),
                product: text(1),
                serial: text(2),
            },
            max_speed: settings.max_speed.1,
            configurations,
        })
    }

    /// Show the device to the host of controller `udc`.
    fn bind(&self, udc: &str) -> Result {
        let mut bound = self.bound.lock();
        if bound.is_some() {
            return Err(EBUSY);
        }
        // Linux finds out while it binds, and says that the controller is
        // busy then.
        let device = Arc::new(self.device().map_err(|_| EBUSY)?);
        let registration = composite::register(device, Some(udc), true)?;
        *bound = Some(Bound {
            udc: udc.into(),
            _registration: registration,
        });
        Ok(())
    }

    /// `unregister_gadget`.
    fn unbind(&self) -> Result {
        self.bound.lock().take().map(drop).ok_or(ENODEV)
    }
}

/// A gadget as it was when it was bound.
struct Device {
    name: String,
    desc: DeviceDescriptor,
    strings: DeviceStrings,
    max_speed: Speed,
    configurations: Vec<(Config, Functions)>,
}

impl CompositeDriver for Device {
    fn name(&self) -> &str {
        &self.name
    }

    fn device(&self) -> DeviceDescriptor {
        self.desc
    }

    fn strings(&self) -> DeviceStrings {
        self.strings.clone()
    }

    fn max_speed(&self) -> Speed {
        self.max_speed
    }

    fn configurations(&self) -> Result<Vec<(Config, Functions)>> {
        Ok(self.configurations.clone())
    }
}

/// `usb_gadget`, where gadgets are made.
struct Gadgets;

#[vtable]
impl GroupOperations for Gadgets {
    type Child = GadgetDir;

    /// `gadgets_make`.
    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<GadgetDir>, Error>> {
        let info = Arc::new(GadgetInfo {
            name: name.to_str().map_err(|_| EINVAL)?.into(),
            bound: Mutex::__new(None),
            settings: Mutex::__new(Settings {
                desc: DeviceDescriptor {
                    bcdDevice: DEFAULT_BCD_DEVICE,
                    ..DeviceDescriptor::default()
                },
                bcd_usb: 0,
                max_packet_size: 0,
                max_speed: MAX_SPEEDS[0],
                languages: Vec::new(),
                configurations: Vec::new(),
            }),
        });
        let functions = configfs_attrs! {
            container: Group<FunctionsDir>,
            data: FunctionsDir,
            child: FunctionDir,
            attributes: [],
        };
        let configs = configfs_attrs! {
            container: Group<ConfigsDir>,
            data: ConfigsDir,
            child: ConfigDir,
            attributes: [],
        };
        let strings = configfs_attrs! {
            container: Group<StringsDir>,
            data: StringsDir,
            child: LanguageDir,
            attributes: [],
        };
        let groups = Vec::from([
            DefaultGroup::new(Group::new(
                c"functions".try_into()?,
                functions,
                FunctionsDir(info.clone()),
            ))?,
            DefaultGroup::new(Group::new(
                c"configs".try_into()?,
                configs,
                ConfigsDir(info.clone()),
            ))?,
            DefaultGroup::new(Group::new(
                c"strings".try_into()?,
                strings,
                StringsDir(info.clone()),
            ))?,
        ]);
        let item_type = configfs_attrs! {
            container: Group<GadgetDir>,
            data: GadgetDir,
            attributes: [
                bDeviceClass: 0,
                bDeviceSubClass: 1,
                bDeviceProtocol: 2,
                bMaxPacketSize0: 3,
                idVendor: 4,
                idProduct: 5,
                bcdDevice: 6,
                bcdUSB: 7,
                UDC: 8,
                max_speed: 9,
            ],
        };
        Ok(Group::with_groups(
            name.try_into()?,
            item_type,
            GadgetDir(info),
            groups,
        ))
    }
}

/// A gadget's directory.
struct GadgetDir(Arc<GadgetInfo>);

/// A number of the device descriptor as a file.
macro_rules! descriptor_file {
    ($id:literal, $form:literal, $($field:ident).+, $parse:ident) => {
        #[vtable]
        impl AttributeOperations<$id> for GadgetDir {
            type Data = GadgetDir;

            fn show(data: &GadgetDir, page: &mut Page) -> Result<usize> {
                let value = data.0.settings.lock().$($field).+;
                show(page, format_args!($form, value))
            }

            fn store(data: &GadgetDir, text: &[u8]) -> Result {
                let value = $parse(text)?;
                data.0.settings.lock().$($field).+ = value;
                Ok(())
            }
        }
    };
}

descriptor_file!(0, "0x{:02x}\n", desc.bDeviceClass, number_u8);
descriptor_file!(1, "0x{:02x}\n", desc.bDeviceSubClass, number_u8);
descriptor_file!(2, "0x{:02x}\n", desc.bDeviceProtocol, number_u8);
// The controller knows better, here as in Linux.
descriptor_file!(3, "0x{:02x}\n", max_packet_size, number_u8);
descriptor_file!(4, "0x{:04x}\n", desc.idVendor, number_u16);
descriptor_file!(5, "0x{:04x}\n", desc.idProduct, number_u16);
descriptor_file!(6, "0x{:04x}\n", desc.bcdDevice, bcd);
// Also not what the host gets: that is by what the device can do.
descriptor_file!(7, "0x{:04x}\n", bcd_usb, bcd);

/// `UDC`: the controller the device is on.
#[vtable]
impl AttributeOperations<8> for GadgetDir {
    type Data = GadgetDir;

    fn show(data: &GadgetDir, page: &mut Page) -> Result<usize> {
        let bound = data.0.bound.lock();
        let name = bound.as_ref().map_or("", |bound| &bound.udc);
        show(page, format_args!("{name}\n"))
    }

    fn store(data: &GadgetDir, text: &[u8]) -> Result {
        if text.contains(&0) {
            return Err(EOVERFLOW);
        }
        match line(text)? {
            "" => data.0.unbind(),
            udc => data.0.bind(udc),
        }
    }
}

/// The speeds a gadget can be kept to. Faster ones than high speed are
/// known by name; no controller here goes that fast.
const MAX_SPEEDS: [(&str, Speed); 5] = [
    ("super-speed-plus", Speed::Super),
    ("super-speed", Speed::Super),
    ("high-speed", Speed::High),
    ("full-speed", Speed::Full),
    ("low-speed", Speed::Low),
];

#[vtable]
impl AttributeOperations<9> for GadgetDir {
    type Data = GadgetDir;

    fn show(data: &GadgetDir, page: &mut Page) -> Result<usize> {
        let (name, _) = data.0.settings.lock().max_speed;
        show(page, format_args!("{name}\n"))
    }

    fn store(data: &GadgetDir, text: &[u8]) -> Result {
        let bound = data.0.bound.lock();
        // As Linux, whatever follows the name.
        let mut speeds = MAX_SPEEDS.iter();
        let speed = speeds.find(|(name, _)| text.starts_with(name.as_bytes()));
        let speed = speed.filter(|_| bound.is_none()).ok_or(EINVAL)?;
        data.0.settings.lock().max_speed = *speed;
        Ok(())
    }
}

/// `strings`, a directory for each language.
struct StringsDir(Arc<GadgetInfo>);

#[vtable]
impl GroupOperations for StringsDir {
    type Child = LanguageDir;

    /// `gadget_language_make`.
    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<LanguageDir>, Error>> {
        let language = language(name)?;
        let mut settings = self.0.settings.lock();
        let known = &mut settings.languages;
        if known.iter().any(|known| known.language == language) {
            return Err(EEXIST);
        }
        if known.len() >= MAX_USB_STRING_LANGS {
            return Err(EOVERFLOW);
        }
        known.push(Language {
            language,
            ..Language::default()
        });
        let item_type = configfs_attrs! {
            container: Group<LanguageDir>,
            data: LanguageDir,
            attributes: [
                manufacturer: 0,
                product: 1,
                serialnumber: 2,
            ],
        };
        let data = LanguageDir {
            info: self.0.clone(),
            language,
        };
        Ok(Group::new(name.try_into()?, item_type, data))
    }

    fn drop_item(&self, child: ArcBorrow<'_, Group<LanguageDir>>) {
        let gone = child.data().language;
        let languages = &mut self.0.settings.lock().languages;
        languages.retain(|known| known.language != gone);
    }
}

/// The device's strings in one language.
struct LanguageDir {
    info: Arc<GadgetInfo>,
    language: u16,
}

impl LanguageDir {
    fn text<T>(&self, index: usize, change: impl FnOnce(&mut String) -> T) -> Result<T> {
        let mut settings = self.info.settings.lock();
        let mut all = settings.languages.iter_mut();
        let known = all.find(|known| known.language == self.language);
        known.map(|l| change(&mut l.texts[index])).ok_or(ENODEV)
    }
}

macro_rules! device_string {
    ($id:literal) => {
        #[vtable]
        impl AttributeOperations<$id> for LanguageDir {
            type Data = LanguageDir;

            fn show(data: &LanguageDir, page: &mut Page) -> Result<usize> {
                let text = data.text($id, |text| text.clone())?;
                show(page, format_args!("{text}\n"))
            }

            fn store(data: &LanguageDir, text: &[u8]) -> Result {
                let new = string(text)?;
                data.text($id, |text| *text = new)
            }
        }
    };
}

device_string!(0);
device_string!(1);
device_string!(2);

/// `configs`, where configurations are made as `name.number`.
struct ConfigsDir(Arc<GadgetInfo>);

#[vtable]
impl GroupOperations for ConfigsDir {
    type Child = ConfigDir;

    /// `config_desc_make`.
    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<ConfigDir>, Error>> {
        let (label, value) = halves(name)?;
        if label.is_empty() {
            return Err(EINVAL);
        }
        let value = number_u8(value.as_bytes())?;
        if value == 0 {
            return Err(EINVAL);
        }
        let strings = configfs_attrs! {
            container: Group<ConfigStringsDir>,
            data: ConfigStringsDir,
            child: ConfigTextDir,
            attributes: [],
        };
        let strings = DefaultGroup::new(Group::new(
            c"strings".try_into()?,
            strings,
            ConfigStringsDir {
                info: self.0.clone(),
                value,
            },
        ))?;
        let item_type = configfs_attrs! {
            container: Group<ConfigDir>,
            data: ConfigDir,
            links: FunctionDir,
            attributes: [
                MaxPower: 0,
                bmAttributes: 1,
            ],
        };
        let directory = name.try_into()?;
        let mut settings = self.0.settings.lock();
        let known = &mut settings.configurations;
        if known.iter().any(|known| known.value == value) {
            return Err(EBUSY);
        }
        known.push(Configuration {
            label: label.into(),
            value,
            attributes: USB_CONFIG_ATT_ONE,
            max_power: VBUS_DRAW,
            strings: Vec::new(),
            functions: Vec::new(),
        });
        let data = ConfigDir {
            info: self.0.clone(),
            value,
        };
        Ok(Group::with_groups(
            directory,
            item_type,
            data,
            Vec::from([strings]),
        ))
    }

    fn drop_item(&self, child: ArcBorrow<'_, Group<ConfigDir>>) {
        let gone = child.data().value;
        let configurations = &mut self.0.settings.lock().configurations;
        configurations.retain(|known| known.value != gone);
    }
}

/// A configuration's directory, with links to its functions.
struct ConfigDir {
    info: Arc<GadgetInfo>,
    value: u8,
}

impl LinkOperations for ConfigDir {
    type Target = FunctionDir;

    /// `config_usb_cfg_link`.
    fn allow_link(&self, target: ArcBorrow<'_, Group<FunctionDir>>) -> Result {
        let instance = &target.data().0;
        let bound = self.info.bound.lock();
        // Not while the host sees the device, and none of another gadget.
        if bound.is_some() || !core::ptr::eq(instance.gadget.as_ptr(), Arc::as_ptr(&self.info)) {
            return Err(EINVAL);
        }
        self.info.configuration(self.value, |configuration| {
            let functions = &mut configuration.functions;
            if functions.iter().any(|known| Arc::ptr_eq(known, instance)) {
                return Err(EEXIST);
            }
            *instance.users.lock() += 1;
            functions.push(instance.clone());
            Ok(())
        })?
    }

    /// `config_usb_cfg_unlink`: the device goes from the host first.
    fn drop_link(&self, target: ArcBorrow<'_, Group<FunctionDir>>) {
        let instance = &target.data().0;
        let mut bound = self.info.bound.lock();
        *bound = None;
        let _ = self.info.configuration(self.value, |configuration| {
            let functions = &mut configuration.functions;
            functions.retain(|known| !Arc::ptr_eq(known, instance));
        });
        *instance.users.lock() -= 1;
    }
}

/// `MaxPower`, in milliamperes.
#[vtable]
impl AttributeOperations<0> for ConfigDir {
    type Data = ConfigDir;

    fn show(data: &ConfigDir, page: &mut Page) -> Result<usize> {
        let power = data.info.configuration(data.value, |c| c.max_power)?;
        show(page, format_args!("{power}\n"))
    }

    fn store(data: &ConfigDir, text: &[u8]) -> Result {
        let power = number_u16(text)?;
        if power.div_ceil(8) > 0xff {
            return Err(ERANGE);
        }
        data.info.configuration(data.value, |c| c.max_power = power)
    }
}

#[vtable]
impl AttributeOperations<1> for ConfigDir {
    type Data = ConfigDir;

    fn show(data: &ConfigDir, page: &mut Page) -> Result<usize> {
        let attributes = data.info.configuration(data.value, |c| c.attributes)?;
        show(page, format_args!("0x{attributes:02x}\n"))
    }

    fn store(data: &ConfigDir, text: &[u8]) -> Result {
        const KNOWN: u8 = USB_CONFIG_ATT_ONE | USB_CONFIG_ATT_SELFPOWER | USB_CONFIG_ATT_WAKEUP;
        let attributes = number_u8(text)?;
        if attributes & USB_CONFIG_ATT_ONE == 0 || attributes & !KNOWN != 0 {
            return Err(EINVAL);
        }
        data.info
            .configuration(data.value, |c| c.attributes = attributes)
    }
}

/// `strings` of a configuration.
struct ConfigStringsDir {
    info: Arc<GadgetInfo>,
    value: u8,
}

#[vtable]
impl GroupOperations for ConfigStringsDir {
    type Child = ConfigTextDir;

    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<ConfigTextDir>, Error>> {
        let language = language(name)?;
        self.info.configuration(self.value, |configuration| {
            let known = &mut configuration.strings;
            if known.iter().any(|(known, _)| *known == language) {
                return Err(EEXIST);
            }
            if known.len() >= MAX_USB_STRING_LANGS {
                return Err(EOVERFLOW);
            }
            known.push((language, String::new()));
            Ok(())
        })??;
        let item_type = configfs_attrs! {
            container: Group<ConfigTextDir>,
            data: ConfigTextDir,
            attributes: [
                configuration: 0,
            ],
        };
        let data = ConfigTextDir {
            info: self.info.clone(),
            value: self.value,
            language,
        };
        Ok(Group::new(name.try_into()?, item_type, data))
    }

    fn drop_item(&self, child: ArcBorrow<'_, Group<ConfigTextDir>>) {
        let gone = child.data().language;
        let _ = self.info.configuration(self.value, |configuration| {
            configuration.strings.retain(|(known, _)| *known != gone);
        });
    }
}

/// What a configuration is called in one language.
struct ConfigTextDir {
    info: Arc<GadgetInfo>,
    value: u8,
    language: u16,
}

impl ConfigTextDir {
    fn text<T>(&self, change: impl FnOnce(&mut String) -> T) -> Result<T> {
        self.info
            .configuration(self.value, |configuration| {
                let mut all = configuration.strings.iter_mut();
                let known = all.find(|(known, _)| *known == self.language);
                known.map(|(_, text)| change(text))
            })?
            .ok_or(ENODEV)
    }
}

#[vtable]
impl AttributeOperations<0> for ConfigTextDir {
    type Data = ConfigTextDir;

    fn show(data: &ConfigTextDir, page: &mut Page) -> Result<usize> {
        let text = data.text(|text| text.clone())?;
        show(page, format_args!("{text}\n"))
    }

    fn store(data: &ConfigTextDir, text: &[u8]) -> Result {
        let new = string(text)?;
        data.text(|text| *text = new)
    }
}

/// `functions`, where functions are made as `kind.name`.
struct FunctionsDir(Arc<GadgetInfo>);

#[vtable]
impl GroupOperations for FunctionsDir {
    type Child = FunctionDir;

    /// `function_make`.
    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<FunctionDir>, Error>> {
        let (kind, _) = halves(name)?;
        let (kind, item_type) = match kind {
            "acm" => {
                let serial = Serial {
                    line: Arc::new(u_serial::alloc_line()?),
                    protocol: Mutex::__new(USB_CDC_ACM_PROTO_AT_V25TER),
                };
                let item_type = configfs_attrs! {
                    container: Group<FunctionDir>,
                    data: FunctionDir,
                    attributes: [
                        port_num: 0,
                        protocol: 1,
                    ],
                };
                (Kind::Acm(serial), item_type)
            }
            "ncm" => {
                let mut options = f_ncm::Options::default();
                options.ether.dev_addr = Some(eth_random_addr());
                options.ether.host_addr = Some(eth_random_addr());
                let network = Network {
                    options,
                    ether: None,
                };
                let item_type = configfs_attrs! {
                    container: Group<FunctionDir>,
                    data: FunctionDir,
                    attributes: [
                        dev_addr: 2,
                        host_addr: 3,
                        qmult: 4,
                        ifname: 5,
                        max_segment_size: 6,
                    ],
                };
                (Kind::Ncm(Mutex::__new(network)), item_type)
            }
            _ => return Err(ENOENT),
        };
        let instance = Instance {
            gadget: Arc::downgrade(&self.0),
            users: Mutex::__new(0),
            kind,
        };
        Ok(Group::new(
            name.try_into()?,
            item_type,
            FunctionDir(Arc::new(instance)),
        ))
    }
}

/// A function's directory.
struct FunctionDir(Arc<Instance>);

/// A function that configurations can have, Linux's `struct
/// usb_function_instance`: its port or interface stays while the device
/// comes and goes.
struct Instance {
    gadget: Weak<GadgetInfo>,
    /// How many configurations have it. Its settings are fixed then. The
    /// lock is taken before that of `kind`.
    users: Mutex<usize>,
    kind: Kind,
}

enum Kind {
    Acm(Serial),
    Ncm(Mutex<Network>),
}

struct Serial {
    line: Arc<Line>,
    protocol: Mutex<u8>,
}

struct Network {
    options: f_ncm::Options,
    /// The interface, there from the first time the device is.
    ether: Option<Arc<Ether>>,
}

impl Instance {
    /// The function for one configuration of a device.
    fn function(&self) -> Result<Arc<dyn Function>> {
        Ok(match &self.kind {
            Kind::Acm(serial) => Acm::with_line(serial.line.clone(), *serial.protocol.lock()),
            Kind::Ncm(network) => {
                let mut network = network.lock();
                let size = network.options.max_segment_size;
                let ether = match &network.ether {
                    Some(ether) => ether.clone(),
                    None => {
                        let ether = Arc::new(Ncm::interface(&network.options)?);
                        network.ether.insert(ether).clone()
                    }
                };
                Ncm::with_interface(ether, size)
            }
        })
    }

    fn serial(&self) -> Result<&Serial> {
        match &self.kind {
            Kind::Acm(serial) => Ok(serial),
            Kind::Ncm(_) => Err(EINVAL),
        }
    }

    fn network<T>(&self, look: impl FnOnce(&mut Network) -> T) -> Result<T> {
        match &self.kind {
            Kind::Ncm(network) => Ok(look(&mut network.lock())),
            Kind::Acm(_) => Err(EINVAL),
        }
    }

    /// Change a setting of an interface, if no configuration has it. An
    /// interface made with the old settings goes; the next device has a new
    /// one.
    fn set(&self, change: impl FnOnce(&mut Network) -> Result) -> Result {
        let users = self.users.lock();
        if *users > 0 {
            return Err(EBUSY);
        }
        self.network(|network| {
            change(network)?;
            network.ether = None;
            Ok(())
        })?
    }
}

/// The number in the port's name.
#[vtable]
impl AttributeOperations<0> for FunctionDir {
    type Data = FunctionDir;

    fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
        show(page, format_args!("{}\n", data.0.serial()?.line.number()))
    }
}

/// The protocol the control interface claims.
#[vtable]
impl AttributeOperations<1> for FunctionDir {
    type Data = FunctionDir;

    fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
        let protocol = *data.0.serial()?.protocol.lock();
        show(page, format_args!("{protocol}\n"))
    }

    fn store(data: &FunctionDir, text: &[u8]) -> Result {
        let users = data.0.users.lock();
        if *users > 0 {
            return Err(EBUSY);
        }
        let protocol = number_u8(text)?;
        *data.0.serial()?.protocol.lock() = protocol;
        Ok(())
    }
}

/// `get_ether_addr`.
fn address(text: &[u8]) -> Result<[u8; ETH_ALEN]> {
    let mut parts = line(text)?.split([':', '.']);
    let mut address = [0; ETH_ALEN];
    for byte in &mut address {
        let part = parts.next().filter(|part| part.len() == 2).ok_or(EINVAL)?;
        *byte = u8::from_str_radix(part, 16).map_err(|_| EINVAL)?;
    }
    if parts.next().is_some() || !is_valid_ether_addr(&address) {
        return Err(EINVAL);
    }
    Ok(address)
}

macro_rules! address_file {
    ($id:literal, $field:ident) => {
        #[vtable]
        impl AttributeOperations<$id> for FunctionDir {
            type Data = FunctionDir;

            fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
                let address = data.0.network(|n| n.options.ether.$field)?;
                let address = address.unwrap_or_default();
                let text = address.map(|byte| alloc::format!("{byte:02x}")).join(":");
                show(page, format_args!("{text}\n"))
            }

            fn store(data: &FunctionDir, text: &[u8]) -> Result {
                data.0.set(|network| {
                    network.options.ether.$field = Some(address(text)?);
                    Ok(())
                })
            }
        }
    };
}

address_file!(2, dev_addr);
address_file!(3, host_addr);

#[vtable]
impl AttributeOperations<4> for FunctionDir {
    type Data = FunctionDir;

    fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
        let qmult = data.0.network(|network| network.options.ether.qmult)?;
        show(page, format_args!("{qmult}\n"))
    }

    fn store(data: &FunctionDir, text: &[u8]) -> Result {
        data.0.set(|network| {
            network.options.ether.qmult = number_u8(text)?.into();
            Ok(())
        })
    }
}

/// The interface's name: a pattern until there is one.
#[vtable]
impl AttributeOperations<5> for FunctionDir {
    type Data = FunctionDir;

    fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
        let name = data.0.network(|network| match &network.ether {
            Some(ether) => ether.name().to_string(),
            None => network.options.ether.ifname.clone(),
        })?;
        show(page, format_args!("{name}\n"))
    }

    /// `gether_set_ifname`.
    fn store(data: &FunctionDir, text: &[u8]) -> Result {
        data.0.set(|network| {
            let name = line(text)?;
            if name.len() >= IFNAMSIZ {
                return Err(E2BIG);
            }
            let odd = |c: char| c == '/' || c == ':' || c.is_ascii_whitespace();
            // Exactly one %d, so that there is always a name left.
            let (_, rest) = name.split_once("%d").ok_or(EINVAL)?;
            if name.contains(odd) || rest.contains('%') || name.find('%') != name.find("%d") {
                return Err(EINVAL);
            }
            network.options.ether.ifname = name.into();
            Ok(())
        })
    }
}

#[vtable]
impl AttributeOperations<6> for FunctionDir {
    type Data = FunctionDir;

    fn show(data: &FunctionDir, page: &mut Page) -> Result<usize> {
        let size = data.0.network(|network| network.options.max_segment_size)?;
        show(page, format_args!("{size}\n"))
    }

    fn store(data: &FunctionDir, text: &[u8]) -> Result {
        data.0.set(|network| {
            let size = usize::from(number_u16(text)?);
            if size > MAX_DATAGRAM_SIZE {
                return Err(EINVAL);
            }
            network.options.max_segment_size = size;
            Ok(())
        })
    }
}

/// `usb_gadget` of configfs; dropping it takes every gadget away.
pub struct GadgetSubsystem {
    _subsystem: Subsystem<Gadgets>,
}

/// Let user space make gadgets, as loading Linux's `libcomposite` does.
pub fn load() -> Result<GadgetSubsystem> {
    let item_type = configfs_attrs! {
        container: Subsystem<Gadgets>,
        data: Gadgets,
        child: GadgetDir,
        attributes: [],
    };
    let subsystem = Subsystem::new(c"usb_gadget", item_type, Gadgets).__pinned_init()?;
    Ok(GadgetSubsystem {
        _subsystem: subsystem,
    })
}
