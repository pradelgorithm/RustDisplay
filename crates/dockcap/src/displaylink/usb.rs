//! Rust USB access through nusb's native IOKit backend, without libusb.
//!
//! Enumeration does not claim an interface. DFU metadata reads claim interface 1;
//! device-control reads use endpoint zero without claiming. No reset, detach,
//! firmware download or bulk OUT operation is performed here.

use std::time::Duration;

use nusb::transfer::{ControlIn, ControlType, Recipient, TransferError};
use nusb::{DeviceInfo, Interface, MaybeFuture};

use super::control::{DeviceQuery, MetadataQuery};

pub fn devices() -> Result<Vec<DeviceInfo>, nusb::Error> {
    Ok(nusb::list_devices()
        .wait()?
        .filter(|d| d.vendor_id() == crate::diag::DISPLAYLINK_VENDOR_ID)
        .collect())
}

#[derive(Debug)]
pub struct UsbLayout {
    pub active_configuration: Result<u8, nusb::ActiveConfigurationError>,
    pub interfaces: Vec<InterfaceLayout>,
}

#[derive(Debug)]
pub struct InterfaceLayout {
    pub configuration: u8,
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<EndpointLayout>,
}

#[derive(Debug)]
pub struct EndpointLayout {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size_raw: u16,
    pub interval: u8,
}

/// Copies cached configuration/endpoint facts without claiming interfaces or
/// selecting an alternate setting. The active-configuration error remains explicit.
pub fn layout(info: &DeviceInfo) -> Result<UsbLayout, nusb::Error> {
    let device = info.open().wait()?;
    let active_configuration = device
        .active_configuration()
        .map(|c| c.configuration_value());
    let mut interfaces = Vec::new();
    for config in device.configurations() {
        for interface in config.interfaces() {
            for alternate in interface.alt_settings() {
                interfaces.push(InterfaceLayout {
                    configuration: config.configuration_value(),
                    number: alternate.interface_number(),
                    alternate: alternate.alternate_setting(),
                    class: alternate.class(),
                    subclass: alternate.subclass(),
                    protocol: alternate.protocol(),
                    endpoints: alternate
                        .endpoints()
                        .map(|e| EndpointLayout {
                            address: e.address(),
                            attributes: e.attributes(),
                            max_packet_size_raw: e.max_packet_size_raw(),
                            interval: e.interval(),
                        })
                        .collect(),
                });
            }
        }
    }
    Ok(UsbLayout {
        active_configuration,
        interfaces,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("selected device does not advertise required interface {0}")]
    MissingInterface(u8),
    #[error("device vendor {0:#06x} is not DisplayLink")]
    WrongVendor(u16),
    #[error("selected device is not a DisplayLink device with DFU interface 1")]
    NotApplicable,
    #[error("USB open/claim failed: {0}")]
    Open(#[from] nusb::Error),
    #[error("this build's metadata query targets interface {expected}, caller claimed {actual}")]
    InterfaceMismatch { expected: u8, actual: u8 },
    #[error("USB metadata query failed: {0}")]
    Transfer(#[from] TransferError),
    #[error(
        "metadata response had {actual} bytes; expected {expected}; raw response: {bytes:02x?}"
    )]
    ResponseLength {
        expected: usize,
        actual: usize,
        bytes: Vec<u8>,
    },
}

/// Reads one recovered device-control response without claiming/resetting an
/// interface or changing configuration. Does not imply video compatibility.
pub fn read_device_query(info: &DeviceInfo, query: DeviceQuery) -> Result<Vec<u8>, QueryError> {
    if info.vendor_id() != crate::diag::DISPLAYLINK_VENDOR_ID {
        return Err(QueryError::WrongVendor(info.vendor_id()));
    }
    let setup = query.setup();
    let recipient = match setup.request_type {
        0xc0 => Recipient::Device,
        0xc1 => {
            if !info
                .interfaces()
                .any(|i| u16::from(i.interface_number()) == setup.index)
            {
                return Err(QueryError::MissingInterface(setup.index as u8));
            }
            Recipient::Interface
        }
        _ => unreachable!("DeviceQuery contains only the two recovered IN request types"),
    };
    let device = info.open().wait()?;
    let bytes = device
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient,
                request: setup.request,
                value: setup.value,
                index: setup.index,
                length: setup.length,
            },
            Duration::from_millis(u64::from(query.timeout_ms())),
        )
        .wait()?;
    if bytes.len() != usize::from(setup.length) {
        return Err(QueryError::ResponseLength {
            expected: usize::from(setup.length),
            actual: bytes.len(),
            bytes,
        });
    }
    Ok(bytes)
}

/// Owns one normally claimed DFU interface. Dropping releases the claim.
pub struct MetadataConnection {
    interface: Interface,
}

impl MetadataConnection {
    pub fn open(info: &DeviceInfo) -> Result<Self, QueryError> {
        if info.vendor_id() != crate::diag::DISPLAYLINK_VENDOR_ID
            || !info
                .interfaces()
                .any(|i| i.interface_number() == 1 && i.class() == 0xfe && i.subclass() == 1)
        {
            return Err(QueryError::NotApplicable);
        }
        let device = info.open().wait()?;
        let interface = device.claim_interface(1).wait()?;
        if !interface
            .descriptor()
            .is_some_and(|d| d.class() == 0xfe && d.subclass() == 1)
        {
            return Err(QueryError::NotApplicable);
        }
        Ok(Self { interface })
    }

    pub fn read(&self, query: MetadataQuery) -> Result<Vec<u8>, QueryError> {
        read_metadata(&self.interface, query)
    }
}

/// Sends one recovered vendor IN query on a caller-owned interface.
///
/// Payloads are returned verbatim. Presence of a DisplayLink VID does not establish
/// DFU/VMM query support: the caller must determine applicability before invoking.
fn read_metadata(interface: &Interface, query: MetadataQuery) -> Result<Vec<u8>, QueryError> {
    let setup = query.observed_setup();
    if u16::from(interface.interface_number()) != setup.index {
        return Err(QueryError::InterfaceMismatch {
            expected: setup.index as u8,
            actual: interface.interface_number(),
        });
    }
    let bytes = interface
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient: Recipient::Interface,
                request: setup.request,
                value: setup.value,
                index: setup.index,
                length: setup.length,
            },
            Duration::from_millis(u64::from(MetadataQuery::TIMEOUT_MS)),
        )
        .wait()?;
    if bytes.len() != usize::from(setup.length) {
        return Err(QueryError::ResponseLength {
            expected: usize::from(setup.length),
            actual: bytes.len(),
            bytes,
        });
    }
    Ok(bytes)
}
