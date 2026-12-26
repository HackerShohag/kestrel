// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What hosts and devices agree on: requests, descriptors, speeds and
//! states, with the names of Linux's `include/uapi/linux/usb/ch9.h`.

use rust_alloc::vec::Vec;

// Bits of `bRequestType`.
pub const USB_DIR_OUT: u8 = 0;
pub const USB_DIR_IN: u8 = 0x80;
pub const USB_TYPE_MASK: u8 = 0x03 << 5;
pub const USB_TYPE_STANDARD: u8 = 0x00 << 5;
pub const USB_TYPE_CLASS: u8 = 0x01 << 5;
pub const USB_TYPE_VENDOR: u8 = 0x02 << 5;
pub const USB_RECIP_MASK: u8 = 0x1f;
pub const USB_RECIP_DEVICE: u8 = 0x00;
pub const USB_RECIP_INTERFACE: u8 = 0x01;
pub const USB_RECIP_ENDPOINT: u8 = 0x02;

// Standard requests.
pub const USB_REQ_GET_STATUS: u8 = 0x00;
pub const USB_REQ_CLEAR_FEATURE: u8 = 0x01;
pub const USB_REQ_SET_FEATURE: u8 = 0x03;
pub const USB_REQ_SET_ADDRESS: u8 = 0x05;
pub const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const USB_REQ_SET_DESCRIPTOR: u8 = 0x07;
pub const USB_REQ_GET_CONFIGURATION: u8 = 0x08;
pub const USB_REQ_SET_CONFIGURATION: u8 = 0x09;
pub const USB_REQ_GET_INTERFACE: u8 = 0x0a;
pub const USB_REQ_SET_INTERFACE: u8 = 0x0b;

// Features of a device and of an endpoint.
pub const USB_DEVICE_SELF_POWERED: u16 = 0;
pub const USB_DEVICE_REMOTE_WAKEUP: u16 = 1;
pub const USB_DEVICE_TEST_MODE: u16 = 2;
pub const USB_ENDPOINT_HALT: u16 = 0;

// Test modes, in the high byte of `wIndex`.
pub const USB_TEST_J: u8 = 1;
pub const USB_TEST_K: u8 = 2;
pub const USB_TEST_SE0_NAK: u8 = 3;
pub const USB_TEST_PACKET: u8 = 4;
pub const USB_TEST_FORCE_ENABLE: u8 = 5;

// Descriptor types.
pub const USB_DT_DEVICE: u8 = 0x01;
pub const USB_DT_CONFIG: u8 = 0x02;
pub const USB_DT_STRING: u8 = 0x03;
pub const USB_DT_INTERFACE: u8 = 0x04;
pub const USB_DT_ENDPOINT: u8 = 0x05;
pub const USB_DT_DEVICE_QUALIFIER: u8 = 0x06;
pub const USB_DT_OTHER_SPEED_CONFIG: u8 = 0x07;
pub const USB_DT_INTERFACE_ASSOCIATION: u8 = 0x0b;
pub const USB_DT_BOS: u8 = 0x0f;
pub const USB_DT_DEVICE_CAPABILITY: u8 = 0x10;
pub const USB_DT_CS_INTERFACE: u8 = USB_TYPE_CLASS | USB_DT_INTERFACE;

// Capabilities in a BOS descriptor.
pub const USB_CAP_TYPE_EXT: u8 = 2;
pub const USB_LPM_SUPPORT: u32 = 1 << 1;
pub const USB_BESL_SUPPORT: u32 = 1 << 2;

// Device and interface classes.
pub const USB_CLASS_COMM: u8 = 2;
pub const USB_CLASS_CDC_DATA: u8 = 0x0a;
/// With subclass 2 and protocol 1: a device whose functions have
/// interface association descriptors.
pub const USB_CLASS_MISC: u8 = 0xef;
pub const USB_CLASS_VENDOR_SPEC: u8 = 0xff;

// Attributes of a configuration.
pub const USB_CONFIG_ATT_ONE: u8 = 1 << 7;
pub const USB_CONFIG_ATT_SELFPOWER: u8 = 1 << 6;
pub const USB_CONFIG_ATT_WAKEUP: u8 = 1 << 5;

// Attributes of an endpoint.
pub const USB_ENDPOINT_NUMBER_MASK: u8 = 0x0f;
pub const USB_ENDPOINT_DIR_MASK: u8 = 0x80;
pub const USB_ENDPOINT_XFERTYPE_MASK: u8 = 0x03;
pub const USB_ENDPOINT_XFER_CONTROL: u8 = 0;
pub const USB_ENDPOINT_XFER_ISOC: u8 = 1;
pub const USB_ENDPOINT_XFER_BULK: u8 = 2;
pub const USB_ENDPOINT_XFER_INT: u8 = 3;
pub const USB_ENDPOINT_MAXP_MASK: u16 = 0x07ff;

/// How fast a link is, `enum usb_device_speed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Speed {
    Unknown,
    Low,
    Full,
    High,
    Super,
}

impl Speed {
    /// Linux's `usb_speed_string`.
    pub fn name(self) -> &'static str {
        match self {
            Speed::Unknown => "UNKNOWN",
            Speed::Low => "low-speed",
            Speed::Full => "full-speed",
            Speed::High => "high-speed",
            Speed::Super => "super-speed",
        }
    }

    /// The speed a property such as `maximum-speed` names
    /// (`usb_get_maximum_speed`).
    pub fn from_name(name: &str) -> Speed {
        [Speed::Low, Speed::Full, Speed::High, Speed::Super]
            .into_iter()
            .find(|speed| speed.name() == name)
            .unwrap_or(Speed::Unknown)
    }
}

/// How far a host has got with a device, `enum usb_device_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    NotAttached,
    Attached,
    Powered,
    Default,
    Address,
    Configured,
    Suspended,
}

impl DeviceState {
    /// Linux's `usb_state_string`.
    pub fn name(self) -> &'static str {
        match self {
            DeviceState::NotAttached => "not attached",
            DeviceState::Attached => "attached",
            DeviceState::Powered => "powered",
            DeviceState::Default => "default",
            DeviceState::Address => "addressed",
            DeviceState::Configured => "configured",
            DeviceState::Suspended => "suspended",
        }
    }
}

/// A control request, `struct usb_ctrlrequest`: the eight bytes of a
/// SETUP packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct CtrlRequest {
    pub bRequestType: u8,
    pub bRequest: u8,
    pub wValue: u16,
    pub wIndex: u16,
    pub wLength: u16,
}

impl CtrlRequest {
    /// The request in a SETUP packet.
    pub fn from_bytes(bytes: [u8; 8]) -> CtrlRequest {
        let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        CtrlRequest {
            bRequestType: bytes[0],
            bRequest: bytes[1],
            wValue: word(2),
            wIndex: word(4),
            wLength: word(6),
        }
    }

    pub fn to_bytes(self) -> [u8; 8] {
        let (value, index, length) = (
            self.wValue.to_le_bytes(),
            self.wIndex.to_le_bytes(),
            self.wLength.to_le_bytes(),
        );
        [
            self.bRequestType,
            self.bRequest,
            value[0],
            value[1],
            index[0],
            index[1],
            length[0],
            length[1],
        ]
    }

    /// Whether the data goes to the host.
    pub fn is_in(&self) -> bool {
        self.bRequestType & USB_DIR_IN != 0
    }
}

/// An endpoint, `struct usb_endpoint_descriptor` (without the two bytes
/// only audio devices use).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct EndpointDescriptor {
    pub bEndpointAddress: u8,
    pub bmAttributes: u8,
    pub wMaxPacketSize: u16,
    pub bInterval: u8,
}

impl EndpointDescriptor {
    pub const LENGTH: u8 = 7;

    pub fn to_bytes(&self) -> [u8; 7] {
        let size = self.wMaxPacketSize.to_le_bytes();
        [
            Self::LENGTH,
            USB_DT_ENDPOINT,
            self.bEndpointAddress,
            self.bmAttributes,
            size[0],
            size[1],
            self.bInterval,
        ]
    }

    /// `usb_endpoint_num`.
    pub fn num(&self) -> u8 {
        self.bEndpointAddress & USB_ENDPOINT_NUMBER_MASK
    }

    /// `usb_endpoint_dir_in`.
    pub fn dir_in(&self) -> bool {
        self.bEndpointAddress & USB_ENDPOINT_DIR_MASK == USB_DIR_IN
    }

    /// `usb_endpoint_type`.
    pub fn xfer_type(&self) -> u8 {
        self.bmAttributes & USB_ENDPOINT_XFERTYPE_MASK
    }

    /// `usb_endpoint_maxp`.
    pub fn maxp(&self) -> u16 {
        self.wMaxPacketSize & USB_ENDPOINT_MAXP_MASK
    }

    /// `usb_endpoint_maxp_mult`: packets in a microframe.
    pub fn maxp_mult(&self) -> u16 {
        (self.wMaxPacketSize >> 11 & 3) + 1
    }
}

/// One descriptor of a function, in the order the host is to read them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Descriptor {
    Interface(InterfaceDescriptor),
    Endpoint(EndpointDescriptor),
    Association(InterfaceAssociation),
    /// A class's own, whole.
    Other(Vec<u8>),
}

impl Descriptor {
    /// Append the descriptor to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Descriptor::Interface(interface) => out.extend(interface.to_bytes()),
            Descriptor::Endpoint(endpoint) => out.extend(endpoint.to_bytes()),
            Descriptor::Association(association) => out.extend(association.to_bytes()),
            Descriptor::Other(bytes) => out.extend(bytes),
        }
    }
}

/// `struct usb_interface_descriptor`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct InterfaceDescriptor {
    pub bInterfaceNumber: u8,
    pub bAlternateSetting: u8,
    pub bNumEndpoints: u8,
    pub bInterfaceClass: u8,
    pub bInterfaceSubClass: u8,
    pub bInterfaceProtocol: u8,
    pub iInterface: u8,
}

impl InterfaceDescriptor {
    pub fn to_bytes(&self) -> [u8; 9] {
        [
            9,
            USB_DT_INTERFACE,
            self.bInterfaceNumber,
            self.bAlternateSetting,
            self.bNumEndpoints,
            self.bInterfaceClass,
            self.bInterfaceSubClass,
            self.bInterfaceProtocol,
            self.iInterface,
        ]
    }
}

/// `struct usb_interface_assoc_descriptor`: interfaces that are one
/// function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct InterfaceAssociation {
    pub bFirstInterface: u8,
    pub bInterfaceCount: u8,
    pub bFunctionClass: u8,
    pub bFunctionSubClass: u8,
    pub bFunctionProtocol: u8,
    pub iFunction: u8,
}

impl InterfaceAssociation {
    pub fn to_bytes(&self) -> [u8; 8] {
        [
            8,
            USB_DT_INTERFACE_ASSOCIATION,
            self.bFirstInterface,
            self.bInterfaceCount,
            self.bFunctionClass,
            self.bFunctionSubClass,
            self.bFunctionProtocol,
            self.iFunction,
        ]
    }
}

/// `struct usb_device_descriptor`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct DeviceDescriptor {
    pub bcdUSB: u16,
    pub bDeviceClass: u8,
    pub bDeviceSubClass: u8,
    pub bDeviceProtocol: u8,
    pub bMaxPacketSize0: u8,
    pub idVendor: u16,
    pub idProduct: u16,
    pub bcdDevice: u16,
    pub iManufacturer: u8,
    pub iProduct: u8,
    pub iSerialNumber: u8,
    pub bNumConfigurations: u8,
}

impl DeviceDescriptor {
    pub fn to_bytes(&self) -> [u8; 18] {
        let mut bytes = [0; 18];
        bytes[0] = 18;
        bytes[1] = USB_DT_DEVICE;
        bytes[2..4].copy_from_slice(&self.bcdUSB.to_le_bytes());
        bytes[4] = self.bDeviceClass;
        bytes[5] = self.bDeviceSubClass;
        bytes[6] = self.bDeviceProtocol;
        bytes[7] = self.bMaxPacketSize0;
        bytes[8..10].copy_from_slice(&self.idVendor.to_le_bytes());
        bytes[10..12].copy_from_slice(&self.idProduct.to_le_bytes());
        bytes[12..14].copy_from_slice(&self.bcdDevice.to_le_bytes());
        bytes[14] = self.iManufacturer;
        bytes[15] = self.iProduct;
        bytes[16] = self.iSerialNumber;
        bytes[17] = self.bNumConfigurations;
        bytes
    }

    /// `struct usb_qualifier_descriptor`: the device at the speed it does
    /// not run at, with `configurations` there.
    pub fn qualifier(&self, configurations: u8) -> [u8; 10] {
        let usb = self.bcdUSB.to_le_bytes();
        [
            10,
            USB_DT_DEVICE_QUALIFIER,
            usb[0],
            usb[1],
            self.bDeviceClass,
            self.bDeviceSubClass,
            self.bDeviceProtocol,
            // High and full speed both use 64-byte control packets here.
            64,
            configurations,
            0,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_descriptors_have_their_wire_form() {
        // GET_DESCRIPTOR(DEVICE), 64 bytes, as every host begins.
        let bytes = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x40, 0x00];
        let request = CtrlRequest::from_bytes(bytes);
        assert_eq!(request.wValue, u16::from(USB_DT_DEVICE) << 8);
        assert_eq!(request.wLength, 64);
        assert!(request.is_in());
        assert_eq!(request.to_bytes(), bytes);

        let endpoint = EndpointDescriptor {
            bEndpointAddress: 0x81,
            bmAttributes: USB_ENDPOINT_XFER_BULK,
            wMaxPacketSize: 0x0a00 | 512,
            bInterval: 0,
        };
        assert_eq!(endpoint.to_bytes(), [7, 5, 0x81, 2, 0x00, 0x0a, 0]);
        assert_eq!((endpoint.num(), endpoint.dir_in()), (1, true));
        assert_eq!((endpoint.maxp(), endpoint.maxp_mult()), (512, 2));
        assert_eq!(Speed::from_name("high-speed"), Speed::High);
        assert_eq!(Speed::from_name("warp"), Speed::Unknown);
    }
}
