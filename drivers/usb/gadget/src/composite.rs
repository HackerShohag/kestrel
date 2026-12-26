// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2003-2008 David Brownell

// Translated in part from Linux 7.3.5's drivers/usb/gadget/composite.c,
// which is GPL-2.0+.

//! Devices made of functions: the part of a gadget driver that is the same
//! for all of them.
//!
//! A [`CompositeDriver`] says what the device is (its descriptor and
//! strings) and gives its configurations their [`Function`]s. [`register`]
//! makes a gadget driver of it, which answers the host's standard requests:
//! descriptors, strings, the choice of a configuration and of an
//! interface's setting. Requests for an interface or an endpoint go to the
//! function that has it.
//!
//! A function answers with a [`Setup`]: the framework owns the request on
//! endpoint zero, which in Linux it lends to the functions.
//!
//! Left out: SuperSpeed (its descriptors, function suspend), OTG, Microsoft
//! OS descriptors, WebUSB, and functions that keep the device hidden while
//! they get ready.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::error::{EBUSY, EINVAL, ENODEV, ENOMEM, EOPNOTSUPP, Result};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::usb::ch9::*;
use kernel::usb::gadget::{
    self, Complete, DriverRegistration, Ep, Gadget, GadgetDriver, Request, SetupStage,
};

/// The size of endpoint zero's buffer (`USB_COMP_EP0_BUFSIZ`).
const EP0_BUFSIZ: usize = 4096;
/// `MAX_CONFIG_INTERFACES`.
const MAX_CONFIG_INTERFACES: usize = 16;
/// The longest string a descriptor holds (`USB_MAX_STRING_LEN`).
pub(crate) const MAX_STRING_LEN: usize = 126;
/// The language of all strings that do not say theirs: US English.
const LANGUAGE: u16 = 0x0409;
/// What the device may draw when a configuration does not say
/// (`CONFIG_USB_GADGET_VBUS_DRAW`), in milliamperes.
pub(crate) const VBUS_DRAW: u16 = 2;
/// A device that draws more than this is not self-powered
/// (`USB_SELF_POWER_VBUS_MAX_DRAW`).
const SELF_POWER_VBUS_MAX_DRAW: u16 = 100;

/// What a function wants done about a control request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setup {
    /// Send this, or nothing but the acknowledgement.
    Reply(Vec<u8>),
    /// Receive the data the host sends and call
    /// [`Function::setup_data`].
    Receive,
}

/// The descriptors of a function at each speed it works at.
#[derive(Clone, Debug, Default)]
pub struct Descriptors {
    pub full: Option<Vec<Descriptor>>,
    pub high: Option<Vec<Descriptor>>,
}

impl Descriptors {
    /// `function_descriptors`: those for `speed`, or for full speed if
    /// there are none.
    fn at(&self, speed: Speed) -> &[Descriptor] {
        match (speed, &self.high, &self.full) {
            (Speed::High, Some(high), _) => high,
            (_, _, Some(full)) => full,
            _ => &[],
        }
    }
}

/// A function that the host turns on: where it runs.
pub struct Active<'a> {
    pub gadget: &'a Arc<Gadget>,
    descriptors: &'a [Descriptor],
}

impl Active<'_> {
    /// Give the endpoint its descriptor for this speed
    /// (`config_ep_by_speed`).
    pub fn configure(&self, ep: &Ep) -> Result {
        let address = ep.address();
        let desc = self.descriptors.iter().find_map(|desc| match desc {
            Descriptor::Endpoint(desc) if desc.bEndpointAddress == address => Some(*desc),
            _ => None,
        });
        ep.set_desc(Some(desc.ok_or(EINVAL)?));
        Ok(())
    }
}

/// What a device can do for its host, Linux's `struct usb_function`.
pub trait Function: Send + Sync {
    fn name(&self) -> &'static str;
    /// Get interfaces, strings and endpoints, and make the descriptors.
    fn bind(&self, binding: &mut Binding<'_>) -> Result<Descriptors>;
    /// Give up what `bind` got. The function is not enabled.
    fn unbind(&self);
    /// The host chose setting `alt` of `interface`: start it, or start it
    /// over.
    fn set_alt(&self, active: &Active<'_>, interface: u8, alt: u8) -> Result;
    /// The setting `interface` has. `None` if there is only the first.
    fn get_alt(&self, interface: u8) -> Option<u8> {
        let _ = interface;
        None
    }
    /// Stop; the host chose another configuration or is gone.
    fn disable(&self);
    /// Answer a control request for one of its interfaces or endpoints. An
    /// error becomes a STALL.
    fn setup(&self, request: &CtrlRequest) -> Result<Setup> {
        let _ = request;
        Err(EOPNOTSUPP)
    }
    /// The data of a request that [`setup`](Function::setup) wanted to
    /// receive. An error halts endpoint zero.
    fn setup_data(&self, request: &CtrlRequest, data: &[u8]) -> Result {
        let _ = (request, data);
        Ok(())
    }
    /// The host sleeps, or woke up.
    fn suspend(&self) {}
    fn resume(&self) {}
}

/// What a configuration is, Linux's `struct usb_configuration`.
#[derive(Clone, Debug)]
pub struct Config {
    /// What the configuration's string says.
    pub text: Text,
    /// The number the host chooses it by, not 0.
    pub value: u8,
    /// `USB_CONFIG_ATT_*`.
    pub attributes: u8,
    /// The current it needs in milliamperes; 0 for the default.
    pub max_power: u16,
}

/// A function in a configuration.
struct Member {
    function: Arc<dyn Function>,
    descriptors: Descriptors,
    interfaces: Vec<u8>,
}

struct Configuration {
    config: Config,
    string: u8,
    members: Vec<Member>,
    next_interface: u8,
}

impl Configuration {
    fn works_at(&self, speed: Speed) -> bool {
        // As in Linux, one function with descriptors for a speed is enough.
        self.members.iter().any(|member| match speed {
            Speed::High => member.descriptors.high.is_some(),
            _ => member.descriptors.full.is_some(),
        })
    }

    fn member_of(&self, interface: u8) -> Option<&Member> {
        self.members
            .iter()
            .find(|member| member.interfaces.contains(&interface))
    }

    /// `encode_bMaxPower`: in units of 2 mA.
    fn encoded_power(&self) -> u8 {
        (self.power().min(500) / 2) as u8
    }

    fn power(&self) -> u16 {
        if self.config.max_power > 0 || self.config.attributes & USB_CONFIG_ATT_SELFPOWER != 0 {
            self.config.max_power
        } else {
            VBUS_DRAW
        }
    }

    /// The configuration descriptor with all that follows it
    /// (`config_buf`).
    fn descriptor(&self, speed: Speed, kind: u8) -> Vec<u8> {
        let mut bytes = Vec::from([
            9,
            kind,
            0,
            0,
            self.next_interface,
            self.config.value,
            self.string,
            USB_CONFIG_ATT_ONE | self.config.attributes,
            self.encoded_power(),
        ]);
        for member in &self.members {
            for descriptor in member.descriptors.at(speed) {
                descriptor.write(&mut bytes);
            }
        }
        let length = (bytes.len() as u16).to_le_bytes();
        bytes[2..4].copy_from_slice(&length);
        bytes
    }
}

/// A string of the device, in every language there is of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text(Vec<(u16, String)>);

impl Text {
    /// The text by language identifier.
    pub fn new(languages: Vec<(u16, String)>) -> Text {
        Text(languages)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for Text {
    /// In US English; no string at all if `text` is empty.
    fn from(text: &str) -> Text {
        match text {
            "" => Text::default(),
            _ => Text(Vec::from([(LANGUAGE, text.into())])),
        }
    }
}

/// The device's strings, by number.
#[derive(Default)]
struct Strings(Vec<Text>);

impl Strings {
    /// Keep `text` and number it (`usb_string_id`); 0 for no string.
    fn add(&mut self, text: Text) -> Result<u8> {
        if text.is_empty() {
            return Ok(0);
        }
        if self.0.len() >= 254 {
            return Err(ENODEV);
        }
        self.0.push(text);
        // 0 is the list of languages.
        Ok(self.0.len() as u8)
    }

    /// The languages there are strings in (`collect_langs`), and US English
    /// if there are no strings.
    fn languages(&self) -> Vec<u16> {
        let mut languages = Vec::new();
        for (language, _) in self.0.iter().flat_map(|text| &text.0) {
            if !languages.contains(language) && languages.len() < MAX_STRING_LEN {
                languages.push(*language);
            }
        }
        if languages.is_empty() {
            languages.push(LANGUAGE);
        }
        languages
    }

    /// The string descriptor numbered `id` (`get_string` with
    /// `usb_gadget_get_string`).
    fn descriptor(&self, language: u16, id: u8) -> Result<Vec<u8>> {
        let words: Vec<u16> = if id == 0 {
            self.languages()
        } else {
            let text = self.0.get(usize::from(id) - 1).ok_or(EINVAL)?;
            let (_, text) = text.0.iter().find(|(l, _)| *l == language).ok_or(EINVAL)?;
            text.encode_utf16().take(MAX_STRING_LEN).collect()
        };
        let mut bytes = Vec::from([2 + 2 * words.len() as u8, USB_DT_STRING]);
        bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
        Ok(bytes)
    }
}

/// A function's or a driver's hands while it is bound.
pub struct Binding<'a> {
    gadget: &'a Arc<Gadget>,
    strings: &'a mut Strings,
    /// The configuration, and the interfaces the function has got.
    configuration: Option<(&'a mut u8, Vec<u8>)>,
}

impl Binding<'_> {
    pub fn gadget(&self) -> &Arc<Gadget> {
        self.gadget
    }

    /// Number a string for a descriptor.
    pub fn string_id(&mut self, text: &str) -> Result<u8> {
        self.strings.add(text.into())
    }

    /// The number of a new interface (`usb_interface_id`).
    pub fn interface_id(&mut self) -> Result<u8> {
        let (next, mine) = self.configuration.as_mut().ok_or(EINVAL)?;
        let id = **next;
        if usize::from(id) >= MAX_CONFIG_INTERFACES {
            return Err(ENODEV);
        }
        **next += 1;
        mine.push(id);
        Ok(id)
    }

    /// Claim an endpoint for the descriptor, which gets its address
    /// (`usb_ep_autoconfig`).
    pub fn ep(&mut self, desc: &mut EndpointDescriptor) -> Result<Arc<Ep>> {
        self.gadget.ep_autoconfig(desc).ok_or(ENODEV)
    }
}

/// What the strings of a device say, by the descriptor's fields.
#[derive(Clone, Debug, Default)]
pub struct DeviceStrings {
    /// Kestrel and the controller's name if not given
    /// (`composite_default_mfr`).
    pub manufacturer: Option<Text>,
    pub product: Text,
    pub serial: Text,
}

/// The functions of one configuration.
pub type Functions = Vec<Arc<dyn Function>>;

/// A device made of functions, Linux's `struct usb_composite_driver`.
pub trait CompositeDriver: Send + Sync {
    fn name(&self) -> &str;
    /// The device's descriptor; the framework fills in the USB version,
    /// the strings and what depends on the controller.
    fn device(&self) -> DeviceDescriptor;
    fn strings(&self) -> DeviceStrings;
    fn max_speed(&self) -> Speed {
        Speed::High
    }
    /// The configurations with their functions.
    fn configurations(&self) -> Result<Vec<(Config, Functions)>>;
    /// The device is bound no more.
    fn unbound(&self) {}
}

/// What is there while the driver is bound, Linux's `struct
/// usb_composite_dev`.
struct Device {
    desc: DeviceDescriptor,
    strings: Strings,
    configurations: Vec<Configuration>,
    /// The one the host chose.
    current: Option<usize>,
    suspended: bool,
}

/// What endpoint zero's request is for.
#[derive(Clone)]
enum Awaited {
    Nothing,
    /// Data for the function.
    Data(Arc<dyn Function>, CtrlRequest),
}

struct Control {
    /// The one request, unless the controller has it.
    request: Option<Box<Request>>,
    /// Its name, to take it back.
    id: u64,
    awaited: Awaited,
}

/// The gadget driver made of a [`CompositeDriver`].
struct Composite {
    driver: Arc<dyn CompositeDriver>,
    device: Mutex<Option<Device>>,
    control: SpinLock<Option<Control>>,
    me: Weak<Composite>,
}

/// The configuration to describe for `kind` of descriptor
/// (`config_desc`): which of the two speeds it is about.
fn described_speed(gadget: &Gadget, other: bool) -> Speed {
    let high = gadget.is_dualspeed() && (gadget.speed() == Speed::High) != other;
    if high { Speed::High } else { Speed::Full }
}

impl Device {
    fn count_configs(&self, speed: Speed) -> u8 {
        self.configurations
            .iter()
            .filter(|configuration| configuration.works_at(speed))
            .count() as u8
    }

    fn current(&self) -> Option<&Configuration> {
        self.configurations.get(self.current?)
    }

    /// `reset_config`.
    fn reset_config(&mut self) {
        if let Some(configuration) = self.current() {
            for member in &configuration.members {
                member.function.disable();
            }
        }
        self.current = None;
    }

    /// `set_config`.
    fn set_config(&mut self, gadget: &Arc<Gadget>, value: u16) -> Result {
        let chosen = match value {
            0 => None,
            _ => Some(
                self.configurations
                    .iter()
                    .position(|c| u16::from(c.config.value) == value)
                    .ok_or(EINVAL)?,
            ),
        };
        self.reset_config();
        let mut result = Ok(());
        let mut power = SELF_POWER_VBUS_MAX_DRAW;
        let mut selfpowered = true;
        if let Some(index) = chosen {
            let configuration = &self.configurations[index];
            gadget.set_state(DeviceState::Configured);
            self.current = Some(index);
            result = Self::start(gadget, configuration);
            power = configuration.power().min(500);
            selfpowered = configuration.config.attributes & USB_CONFIG_ATT_SELFPOWER != 0;
            if result.is_ok() {
                let wakeup = configuration.config.attributes & USB_CONFIG_ATT_WAKEUP != 0;
                // Not every controller can.
                let _ = gadget.set_remote_wakeup(wakeup);
            } else {
                self.reset_config();
            }
        }
        let _ = gadget.set_selfpowered(power <= SELF_POWER_VBUS_MAX_DRAW && selfpowered);
        let _ = gadget.vbus_draw(u32::from(power));
        result
    }

    /// Set every interface to its first setting.
    fn start(gadget: &Arc<Gadget>, configuration: &Configuration) -> Result {
        for interface in 0..configuration.next_interface {
            let Some(member) = configuration.member_of(interface) else {
                break;
            };
            let active = Active {
                gadget,
                descriptors: member.descriptors.at(gadget.speed()),
            };
            member.function.set_alt(&active, interface, 0)?;
        }
        Ok(())
    }

    /// The USB version to claim: a host asks for the BOS descriptor from
    /// 2.01 on.
    fn usb_version(gadget: &Gadget) -> u16 {
        if gadget.caps().lpm_capable {
            0x0201
        } else {
            0x0200
        }
    }

    /// `bos_desc`: what the device can do beyond USB 2.0.
    fn bos(&self, gadget: &Gadget) -> Vec<u8> {
        let mut bytes = Vec::from([5, USB_DT_BOS, 5, 0, 0]);
        if gadget.caps().lpm_capable {
            bytes.extend([7, USB_DT_DEVICE_CAPABILITY, USB_CAP_TYPE_EXT]);
            bytes.extend((USB_LPM_SUPPORT | USB_BESL_SUPPORT).to_le_bytes());
            bytes[4] = 1;
        }
        bytes[2] = bytes.len() as u8;
        bytes
    }

    /// The descriptor the host asked for.
    fn descriptor(&self, gadget: &Gadget, request: &CtrlRequest) -> Result<Vec<u8>> {
        let [index, kind] = request.wValue.to_le_bytes();
        match kind {
            USB_DT_DEVICE => {
                let mut desc = self.desc;
                desc.bNumConfigurations = self.count_configs(described_speed(gadget, false));
                desc.bMaxPacketSize0 = gadget.ep0().maxpacket() as u8;
                desc.bcdUSB = Self::usb_version(gadget);
                Ok(desc.to_bytes().into())
            }
            USB_DT_DEVICE_QUALIFIER if gadget.is_dualspeed() => {
                let configurations = self.count_configs(described_speed(gadget, true));
                let mut desc = self.desc;
                desc.bcdUSB = Self::usb_version(gadget);
                Ok(desc.qualifier(configurations).into())
            }
            USB_DT_OTHER_SPEED_CONFIG if !gadget.is_dualspeed() => Err(EOPNOTSUPP),
            USB_DT_CONFIG | USB_DT_OTHER_SPEED_CONFIG => {
                let speed = described_speed(gadget, kind == USB_DT_OTHER_SPEED_CONFIG);
                self.configurations
                    .iter()
                    .filter(|configuration| configuration.works_at(speed))
                    .nth(usize::from(index))
                    .map(|configuration| configuration.descriptor(speed, kind))
                    .ok_or(EINVAL)
            }
            USB_DT_STRING => self.strings.descriptor(request.wIndex, index),
            USB_DT_BOS if gadget.caps().lpm_capable => Ok(self.bos(gadget)),
            _ => Err(EOPNOTSUPP),
        }
    }

    /// The function a request that is not the framework's goes to.
    fn addressee(&self, request: &CtrlRequest) -> Option<Arc<dyn Function>> {
        let configuration = self.current()?;
        let member = match request.bRequestType & USB_RECIP_MASK {
            USB_RECIP_INTERFACE => configuration.member_of(request.wIndex as u8),
            USB_RECIP_ENDPOINT => {
                let address = request.wIndex as u8 & (USB_DIR_IN | USB_ENDPOINT_NUMBER_MASK);
                configuration.members.iter().find(|member| {
                    let all = [&member.descriptors.full, &member.descriptors.high];
                    all.into_iter().flatten().flatten().any(|desc| {
                        matches!(desc, Descriptor::Endpoint(ep) if ep.bEndpointAddress == address)
                    })
                })
            }
            _ => None,
        };
        // The only function gets what names nobody.
        let member = member.or(match &configuration.members[..] {
            [only] => Some(only),
            _ => None,
        });
        member.map(|member| member.function.clone())
    }

    fn members(&self) -> impl Iterator<Item = &Member> {
        self.configurations
            .iter()
            .flat_map(|configuration| &configuration.members)
    }
}

impl Composite {
    /// Endpoint zero's request is done (`composite_setup_complete`).
    fn control_done(&self, ep: &Arc<Ep>, request: Box<Request>) {
        let status = request.status;
        let short = request.actual != request.length;
        let received = request.received().to_vec();
        let awaited = {
            let mut control = self.control.lock();
            match control.as_mut() {
                Some(control) => {
                    control.request = Some(request);
                    core::mem::replace(&mut control.awaited, Awaited::Nothing)
                }
                // Unbound meanwhile.
                None => return,
            }
        };
        if let Awaited::Data(function, setup) = awaited
            && status.is_ok()
            && (short || function.setup_data(&setup, &received).is_err())
        {
            let _ = ep.set_halt();
        }
    }

    /// Answer on endpoint zero (`composite_ep0_queue`).
    fn answer(&self, gadget: &Gadget, wanted: usize, data: &[u8], awaited: Awaited) -> Result {
        let mut request = {
            let mut control = self.control.lock();
            let control = control.as_mut().ok_or(ENODEV)?;
            // The controller gives the last answer back before it reports
            // the next request.
            let request = control.request.take().ok_or(EBUSY)?;
            control.awaited = awaited.clone();
            request
        };
        if matches!(awaited, Awaited::Data(..)) {
            request.length = wanted;
            request.zero = false;
        } else {
            request.fill(&data[..data.len().min(wanted)]);
            request.zero = request.length < wanted;
        }
        gadget.ep0().queue(request).map_err(|failed| {
            if let Some(control) = self.control.lock().as_mut() {
                control.request = Some(failed.request);
                control.awaited = Awaited::Nothing;
            }
            failed.error
        })
    }

    /// Bind each function of each configuration.
    fn build(&self, gadget: &Arc<Gadget>) -> Result<Device> {
        let mut device = Device {
            desc: self.driver.device(),
            strings: Strings::default(),
            configurations: Vec::new(),
            current: None,
            suspended: false,
        };
        let texts = self.driver.strings();
        let manufacturer = texts.manufacturer.unwrap_or_else(|| {
            let version = env!("CARGO_PKG_VERSION");
            Text::from(&*alloc::format!("Kestrel {version} with {}", gadget.name()))
        });
        device.desc.iManufacturer = device.strings.add(manufacturer)?;
        device.desc.iProduct = device.strings.add(texts.product)?;
        device.desc.iSerialNumber = device.strings.add(texts.serial)?;
        for (config, functions) in self.driver.configurations()? {
            let known = &device.configurations;
            let built = if config.value == 0 {
                Err(EINVAL)
            } else if known.iter().any(|c| c.config.value == config.value) {
                Err(EBUSY)
            } else {
                Self::build_configuration(gadget, &mut device.strings, config, functions)
            };
            match built {
                Ok(configuration) => device.configurations.push(configuration),
                Err(error) => {
                    device.members().for_each(|m| m.function.unbind());
                    return Err(error);
                }
            }
            // Only one configuration is on at a time, so the next can have
            // the same endpoints.
            gadget.ep_autoconfig_reset();
        }
        Ok(device)
    }

    /// `usb_add_config`.
    fn build_configuration(
        gadget: &Arc<Gadget>,
        strings: &mut Strings,
        mut config: Config,
        functions: Vec<Arc<dyn Function>>,
    ) -> Result<Configuration> {
        let string = strings.add(core::mem::take(&mut config.text))?;
        // `check_remote_wakeup_config`.
        if !gadget.caps().wakeup_capable {
            config.attributes &= !USB_CONFIG_ATT_WAKEUP;
        }
        let mut configuration = Configuration {
            config,
            string,
            members: Vec::new(),
            next_interface: 0,
        };
        let mut result = Ok(());
        for function in functions {
            let mut binding = Binding {
                gadget,
                strings,
                configuration: Some((&mut configuration.next_interface, Vec::new())),
            };
            match function.bind(&mut binding) {
                Ok(descriptors) => {
                    let interfaces = binding.configuration.map(|(_, mine)| mine);
                    configuration.members.push(Member {
                        function,
                        descriptors,
                        interfaces: interfaces.unwrap_or_default(),
                    });
                }
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        // The buffer of endpoint zero has to hold the descriptors.
        let too_long = [Speed::Full, Speed::High]
            .iter()
            .any(|speed| configuration.descriptor(*speed, USB_DT_CONFIG).len() > EP0_BUFSIZ);
        let result = result
            .and(if too_long { Err(EINVAL) } else { Ok(()) })
            .and_then(|()| gadget.check_config());
        if let Err(error) = result {
            for member in &configuration.members {
                member.function.unbind();
            }
            return Err(error);
        }
        Ok(configuration)
    }

    /// `composite_setup` for the requests the framework answers itself.
    /// `None` for the others.
    fn standard(
        &self,
        gadget: &Arc<Gadget>,
        device: &mut Device,
        request: &CtrlRequest,
    ) -> Option<Result<Vec<u8>>> {
        const DEVICE_IN: u8 = USB_DIR_IN;
        const INTERFACE_IN: u8 = USB_DIR_IN | USB_RECIP_INTERFACE;
        let interface = request.wIndex as u8;
        Some(match (request.bRequestType, request.bRequest) {
            (DEVICE_IN, USB_REQ_GET_DESCRIPTOR) => device.descriptor(gadget, request),
            (0, USB_REQ_SET_CONFIGURATION) => device
                .set_config(gadget, request.wValue)
                .map(|()| Vec::new()),
            (DEVICE_IN, USB_REQ_GET_CONFIGURATION) => Ok(Vec::from([device
                .current()
                .map_or(0, |configuration| configuration.config.value)])),
            (USB_RECIP_INTERFACE, USB_REQ_SET_INTERFACE) => {
                let member = device.current().and_then(|c| c.member_of(interface));
                match member {
                    None => Err(EOPNOTSUPP),
                    // Without other settings only the first can be chosen.
                    Some(member)
                        if request.wValue != 0 && member.function.get_alt(interface).is_none() =>
                    {
                        Err(EOPNOTSUPP)
                    }
                    Some(member) => {
                        let active = Active {
                            gadget,
                            descriptors: member.descriptors.at(gadget.speed()),
                        };
                        member
                            .function
                            .set_alt(&active, interface, request.wValue as u8)
                            .map(|()| Vec::new())
                    }
                }
            }
            (INTERFACE_IN, USB_REQ_GET_INTERFACE) => device
                .current()
                .and_then(|c| c.member_of(interface))
                .map(|member| Vec::from([member.function.get_alt(interface).unwrap_or(0)]))
                .ok_or(EOPNOTSUPP),
            _ => return None,
        })
    }

    /// Stop the functions (`__composite_disconnect`).
    fn stop(&self) {
        if let Some(device) = self.device.lock().as_mut() {
            device.suspended = false;
            device.reset_config();
        }
    }
}

impl GadgetDriver for Composite {
    fn function(&self) -> &str {
        self.driver.name()
    }

    fn max_speed(&self) -> Speed {
        self.driver.max_speed()
    }

    /// `composite_bind`.
    fn bind(self: Arc<Self>, gadget: &Arc<Gadget>) -> Result {
        let me = self.me.clone();
        let complete: Complete = Arc::new(move |ep, request| {
            if let Some(composite) = me.upgrade() {
                composite.control_done(ep, request);
            }
        });
        let request = gadget
            .ep0()
            .alloc_request(EP0_BUFSIZ, complete)
            .map_err(|_| ENOMEM)?;
        let _ = gadget.set_selfpowered(VBUS_DRAW <= SELF_POWER_VBUS_MAX_DRAW);
        gadget.ep_autoconfig_reset();
        let device = self.build(gadget).inspect_err(|_| self.driver.unbound())?;
        *self.device.lock() = Some(device);
        *self.control.lock() = Some(Control {
            id: request.id(),
            request: Some(request),
            awaited: Awaited::Nothing,
        });
        pr_info!("{} gadget: {} ready\n", self.driver.name(), gadget.name());
        Ok(())
    }

    /// `composite_unbind`.
    fn unbind(&self, gadget: &Arc<Gadget>) {
        // The controller stopped everything before, except perhaps the
        // last answer.
        let pending = {
            let control = self.control.lock();
            control
                .as_ref()
                .and_then(|control| control.request.is_none().then_some(control.id))
        };
        if let Some(id) = pending {
            let _ = gadget.ep0().dequeue(id);
        }
        let device = self.device.lock().take();
        if let Some(mut device) = device {
            device.reset_config();
            device.members().for_each(|member| member.function.unbind());
        }
        *self.control.lock() = None;
        gadget.ep_autoconfig_reset();
        self.driver.unbound();
    }

    /// `composite_setup`.
    fn setup(&self, gadget: &Arc<Gadget>, request: &CtrlRequest) -> Result<SetupStage> {
        let mut wanted = usize::from(request.wLength);
        if wanted > EP0_BUFSIZ {
            if !request.is_in() {
                return Err(EOPNOTSUPP);
            }
            wanted = EP0_BUFSIZ;
        }
        let function = {
            let mut device = self.device.lock();
            let device = device.as_mut().ok_or(ENODEV)?;
            let standard = if request.bRequestType & USB_TYPE_MASK == USB_TYPE_STANDARD {
                self.standard(gadget, device, request)
            } else {
                None
            };
            if let Some(answer) = standard {
                self.answer(gadget, wanted, &answer?, Awaited::Nothing)?;
                return Ok(SetupStage::Queued);
            }
            device.addressee(request).ok_or(EOPNOTSUPP)?
        };
        match function.setup(request)? {
            Setup::Reply(data) => self.answer(gadget, wanted, &data, Awaited::Nothing)?,
            Setup::Receive => {
                self.answer(gadget, wanted, &[], Awaited::Data(function, *request))?
            }
        }
        Ok(SetupStage::Queued)
    }

    fn disconnect(&self, gadget: &Arc<Gadget>) {
        let _ = gadget.vbus_draw(0);
        self.stop();
    }

    fn reset(&self, gadget: &Arc<Gadget>) {
        // The battery charging specification allows this much to a device
        // that is not configured.
        let _ = gadget.vbus_draw(100);
        self.stop();
    }

    /// `composite_suspend`.
    fn suspend(&self, gadget: &Arc<Gadget>) {
        if let Some(device) = self.device.lock().as_mut() {
            if let Some(configuration) = device.current() {
                for member in &configuration.members {
                    member.function.suspend();
                }
                if configuration.config.attributes & USB_CONFIG_ATT_SELFPOWER != 0 {
                    let _ = gadget.set_selfpowered(true);
                }
            }
            device.suspended = true;
        }
        let _ = gadget.vbus_draw(2);
    }

    /// `composite_resume`.
    fn resume(&self, gadget: &Arc<Gadget>) {
        let mut power = VBUS_DRAW.min(100);
        if let Some(device) = self.device.lock().as_mut() {
            if let Some(configuration) = device.current() {
                for member in &configuration.members {
                    member.function.resume();
                }
                power = match configuration.config.max_power {
                    0 => VBUS_DRAW,
                    power => power.min(500),
                };
                let selfpowered = configuration.config.attributes & USB_CONFIG_ATT_SELFPOWER != 0;
                let _ = gadget.set_selfpowered(power <= SELF_POWER_VBUS_MAX_DRAW && selfpowered);
            }
            device.suspended = false;
        }
        let _ = gadget.vbus_draw(u32::from(power));
    }
}

/// Make a gadget driver of `driver` and bind it to the controller
/// `udc_name`, or the first that is free, now or when it comes
/// (`usb_composite_probe`), or with `existing_only` only now.
pub fn register(
    driver: Arc<dyn CompositeDriver>,
    udc_name: Option<&str>,
    existing_only: bool,
) -> Result<DriverRegistration> {
    let composite = Arc::new_cyclic(|me| Composite {
        driver,
        device: Mutex::__new(None),
        control: SpinLock::__new(None),
        me: me.clone(),
    });
    gadget::register_driver(composite, udc_name, existing_only)
}
