//! Vendor IN queries traced at ARM64 VA 0x1001fbfe8.
//!
//! The USB setup-field interpretation is inferred from the transport call; constants,
//! response lengths and diagnostic names are observed in the executable. Hardware
//! applicability and payload field meanings remain unverified. These are DFU/VMM
//! metadata queries, not the display-rendering startup sequence.

/// A USB control-transfer setup packet, serialized independently of host alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupPacket {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

/// Request used by the transport factory to read its device-family word.
/// Recovered at 0x100285134 via the vendor-IN wrapper 0x10027bc0c.
pub const DEVICE_FAMILY_SETUP: SetupPacket = SetupPacket {
    request_type: 0xc0,
    request: 6,
    value: 0,
    index: 0,
    length: 4,
};
pub const DEVICE_QUERY_TIMEOUT_MS: u32 = 5_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceQuery {
    FamilyWord,
    /// Optional network address response copied at 0x100230284.
    Descriptor22,
}

impl DeviceQuery {
    pub fn setup(self) -> SetupPacket {
        match self {
            Self::FamilyWord => DEVICE_FAMILY_SETUP,
            Self::Descriptor22 => SetupPacket {
                request_type: 0xc1,
                request: 0x22,
                value: 1,
                index: 0,
                length: 28,
            },
        }
    }
    pub fn timeout_ms(self) -> u32 {
        match self {
            Self::FamilyWord => DEVICE_QUERY_TIMEOUT_MS,
            Self::Descriptor22 => 1_000,
        }
    }
}

/// Optional DL3 network transport address, consumed at 0x10023033c.
/// This does not describe the USB video endpoints. Unknown fields are retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkDescriptor {
    raw: [u8; 28],
}

impl NetworkDescriptor {
    pub fn parse(bytes: &[u8]) -> Result<Self, NetworkDescriptorLength> {
        Ok(Self {
            raw: bytes
                .try_into()
                .map_err(|_| NetworkDescriptorLength(bytes.len()))?,
        })
    }

    pub fn raw(&self) -> &[u8; 28] {
        &self.raw
    }

    pub fn flags(&self) -> u32 {
        u32::from_le_bytes(self.raw[..4].try_into().unwrap())
    }

    /// The vendor formats the little-endian address word from highest octet first.
    pub fn endpoint(&self) -> Option<std::net::SocketAddrV4> {
        let address = u32::from_le_bytes(self.raw[4..8].try_into().unwrap());
        let port = u16::from_le_bytes(self.raw[24..26].try_into().unwrap());
        (self.flags() & 6 == 6 && address != 0 && port != 0)
            .then(|| std::net::SocketAddrV4::new(address.into(), port))
    }

    /// Source retries after 500 ms only when both prerequisite bits are set,
    /// the address/port is absent, and bit 8 is set. No polling is performed here.
    pub fn retry_pending(&self) -> bool {
        self.flags() & 0x106 == 0x106 && self.endpoint().is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("network descriptor has {0} bytes; expected exactly 28")]
pub struct NetworkDescriptorLength(pub usize);

impl SetupPacket {
    pub fn to_bytes(self) -> [u8; 8] {
        let value = self.value.to_le_bytes();
        let index = self.index.to_le_bytes();
        let length = self.length.to_le_bytes();
        [
            self.request_type,
            self.request,
            value[0],
            value[1],
            index[0],
            index[1],
            length[0],
            length[1],
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataQuery {
    CustomerAndBoardId,
    DeviceType,
    FirmwareVersion,
    FirmwareDescriptor,
}

impl MetadataQuery {
    pub const ALL: [Self; 4] = [
        Self::CustomerAndBoardId,
        Self::DeviceType,
        Self::FirmwareVersion,
        Self::FirmwareDescriptor,
    ];

    pub fn diagnostic_name(self) -> &'static str {
        match self {
            Self::CustomerAndBoardId => "DfuGetVmmDeviceCustomerAndBoardId",
            Self::DeviceType => "DfuGetVmmDeviceType",
            Self::FirmwareVersion => "DfuGetVmmDeviceFirmwareVersion",
            Self::FirmwareDescriptor => "DfuGetFirmwareDescriptor",
        }
    }

    /// Reproduces this build's constants, including its fixed interface index of 1.
    /// This is not a discovery result and must not select a live interface by itself.
    pub fn observed_setup(self) -> SetupPacket {
        let (request, length) = match self {
            Self::CustomerAndBoardId => (0xfb, 4),
            Self::DeviceType => (0xfc, 3),
            Self::FirmwareVersion => (0xfd, 6),
            Self::FirmwareDescriptor => (0xfe, 16),
        };
        SetupPacket {
            request_type: 0xc1,
            request,
            value: 0,
            index: 1,
            length,
        }
    }

    /// Observed timeout argument, in milliseconds under the transport interpretation.
    pub const TIMEOUT_MS: u32 = 5_000;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DescriptorError {
    #[error("firmware descriptor has {0} bytes; expected exactly 16")]
    Length(usize),
    #[error("firmware descriptor prefix is {0:02x?}; expected [10, 40]")]
    Prefix([u8; 2]),
    #[error("firmware id byte {index} is invalid: {value:#04x}")]
    FirmwareId { index: usize, value: u8 },
}

/// Validated 16-byte response to request FE, recovered at 0x1001f7b04.
/// Uninterpreted bytes 5..7 and the original ID padding are preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareDescriptor {
    raw: [u8; 16],
}

impl FirmwareDescriptor {
    pub fn parse(bytes: &[u8]) -> Result<Self, DescriptorError> {
        let raw: [u8; 16] = bytes
            .try_into()
            .map_err(|_| DescriptorError::Length(bytes.len()))?;
        if raw[..2] != [16, 0x40] {
            return Err(DescriptorError::Prefix([raw[0], raw[1]]));
        }
        for (index, &value) in raw[8..].iter().enumerate() {
            if value != 0 && !(0x20..=0x7e).contains(&value) {
                return Err(DescriptorError::FirmwareId { index, value });
            }
        }
        Ok(Self { raw })
    }

    pub fn raw(&self) -> &[u8; 16] {
        &self.raw
    }
    pub fn version_bytes(&self) -> [u8; 3] {
        [self.raw[2], self.raw[3], self.raw[4]]
    }
    pub fn firmware_id(&self) -> &[u8] {
        &self.raw[8..16]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_control_recipes_preserve_recipient_value_and_timeout() {
        assert_eq!(
            DeviceQuery::FamilyWord.setup().to_bytes(),
            [0xc0, 6, 0, 0, 0, 0, 4, 0]
        );
        assert_eq!(DeviceQuery::FamilyWord.timeout_ms(), 5500);
        assert_eq!(
            DeviceQuery::Descriptor22.setup().to_bytes(),
            [0xc1, 0x22, 1, 0, 0, 0, 28, 0]
        );
        assert_eq!(DeviceQuery::Descriptor22.timeout_ms(), 1000);
    }

    #[test]
    fn network_descriptor_matches_consumer_gates_and_integer_endianness() {
        let mut raw = [0; 28];
        assert!(NetworkDescriptor::parse(&raw).unwrap().endpoint().is_none());
        raw[4..8].copy_from_slice(&0xc0a80102u32.to_le_bytes());
        raw[24..26].copy_from_slice(&32101u16.to_le_bytes());
        for flags in 0u32..8 {
            raw[..4].copy_from_slice(&flags.to_le_bytes());
            let parsed = NetworkDescriptor::parse(&raw).unwrap();
            assert_eq!(
                parsed.endpoint().map(|a| a.to_string()),
                (flags & 6 == 6).then(|| "192.168.1.2:32101".into())
            );
            assert_eq!(parsed.raw(), &raw);
        }
        raw[..4].copy_from_slice(&0x106u32.to_le_bytes());
        assert!(!NetworkDescriptor::parse(&raw).unwrap().retry_pending());
        raw[24..26].fill(0);
        assert!(NetworkDescriptor::parse(&raw).unwrap().retry_pending());
        raw[0] = 2;
        assert!(!NetworkDescriptor::parse(&raw).unwrap().retry_pending());
        for length in 0..28 {
            assert_eq!(
                NetworkDescriptor::parse(&raw[..length]),
                Err(NetworkDescriptorLength(length))
            );
        }
        assert_eq!(
            NetworkDescriptor::parse(&[0; 29]),
            Err(NetworkDescriptorLength(29))
        );
    }

    #[test]
    fn setups_match_recovered_call_and_response_size_table() {
        let expected = [
            [0xc1, 0xfb, 0, 0, 1, 0, 4, 0],
            [0xc1, 0xfc, 0, 0, 1, 0, 3, 0],
            [0xc1, 0xfd, 0, 0, 1, 0, 6, 0],
            [0xc1, 0xfe, 0, 0, 1, 0, 16, 0],
        ];
        for (query, expected) in MetadataQuery::ALL.into_iter().zip(expected) {
            assert_eq!(query.observed_setup().to_bytes(), expected);
        }
    }

    #[test]
    fn descriptor_decodes_observed_dell_response_and_retains_opaque_fields() {
        let raw = [
            0x10, 0x40, 0x0c, 0x03, 0x25, 0x0a, 0x0c, 0x6d, b'R', b'i', b'd', b'g', b'e', b'D',
            b'o', b'c',
        ];
        let descriptor = FirmwareDescriptor::parse(&raw).unwrap();
        assert_eq!(descriptor.version_bytes(), [12, 3, 37]);
        assert_eq!(descriptor.firmware_id(), b"RidgeDoc");
        assert_eq!(descriptor.raw(), &raw);
        for length in 0..16 {
            assert!(FirmwareDescriptor::parse(&raw[..length]).is_err());
        }
        let mut longer = raw.to_vec();
        longer.push(0);
        assert!(matches!(
            FirmwareDescriptor::parse(&longer),
            Err(DescriptorError::Length(17))
        ));
    }

    #[test]
    fn descriptor_validates_signature_and_exact_id_character_rules() {
        let mut raw = [0; 16];
        raw[0] = 16;
        raw[1] = 0x40;
        assert!(FirmwareDescriptor::parse(&raw).is_ok());
        for value in 0u8..=255 {
            raw[8] = value;
            assert_eq!(
                FirmwareDescriptor::parse(&raw).is_ok(),
                value == 0 || (0x20..=0x7e).contains(&value)
            );
        }
        raw[8] = 0;
        raw[1] = 0x41;
        assert!(matches!(
            FirmwareDescriptor::parse(&raw),
            Err(DescriptorError::Prefix(_))
        ));
    }
}
