//! Partial DL3 framing recovered from producers and transport length consumers.
//!
//! The caller must supply one already-delimited packet. This does not recognize USB
//! traffic, validate a sync word/checksum, decode atoms, or reconstruct fragmented data.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Nop,
    Reset,
    Transaction,
    Map,
    Data,
    Unknown(u8),
}

impl Kind {
    pub fn from_nibble(value: u8) -> Self {
        match value & 0xf {
            0 => Self::Nop,
            1 => Self::Reset,
            2 => Self::Transaction,
            3 => Self::Map,
            4 => Self::Data,
            n => Self::Unknown(n),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidTransportCounter(u8),
    InvalidSessionSelector {
        low5: u8,
        high3: u8,
    },
    TruncatedHeader(usize),
    LengthMismatch {
        declared: usize,
        actual: usize,
    },
    InvalidExtensionLength {
        packet_length: usize,
        extension_length: usize,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid DL3 packet: {self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Debug)]
pub struct Packet<'a> {
    raw: &'a [u8],
    payload_offset: usize,
}

impl<'a> Packet<'a> {
    pub const HEADER_BYTES: usize = 16;
    /// The length word excludes the first four physical bytes.
    pub const LENGTH_PREFIX_BYTES: usize = 4;
    pub const MAX_BYTES: usize = u16::MAX as usize + Self::LENGTH_PREFIX_BYTES;

    pub fn parse(raw: &'a [u8]) -> Result<Self, Error> {
        if raw.len() < Self::HEADER_BYTES {
            return Err(Error::TruncatedHeader(raw.len()));
        }
        let declared = usize::from(u16::from_le_bytes([raw[2], raw[3]]));
        if declared + Self::LENGTH_PREFIX_BYTES != raw.len() {
            return Err(Error::LengthMismatch {
                declared,
                actual: raw.len(),
            });
        }
        let extension_length = usize::from(raw[11]);
        let payload_offset = Self::HEADER_BYTES + extension_length;
        if payload_offset > raw.len() {
            return Err(Error::InvalidExtensionLength {
                packet_length: raw.len(),
                extension_length,
            });
        }
        Ok(Self {
            raw,
            payload_offset,
        })
    }

    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }

    /// Physical stride observed in the vendor's packet-buffer walker (0x100214884).
    /// Alignment bytes belong to the transport buffer, not to `raw()` or payload.
    pub fn aligned_stride(&self) -> usize {
        (self.raw.len() + 3) & !3
    }
    pub fn header(&self) -> &'a [u8] {
        &self.raw[..Self::HEADER_BYTES]
    }
    pub fn extension(&self) -> &'a [u8] {
        &self.raw[Self::HEADER_BYTES..self.payload_offset]
    }
    pub fn payload(&self) -> &'a [u8] {
        &self.raw[self.payload_offset..]
    }
    pub fn kind(&self) -> Kind {
        Kind::from_nibble(self.raw[4])
    }
    pub fn flags(&self) -> u8 {
        self.raw[5]
    }
    /// The logger labels this byte `ss`; session/sequence semantics remain unresolved.
    pub fn session_sequence_raw(&self) -> u8 {
        self.raw[8]
    }
    /// The logger labels these ten bits `b` / `off` depending on context.
    pub fn block_or_offset_raw(&self) -> u16 {
        u16::from_le_bytes([self.raw[6], self.raw[7]]) & 0x3ff
    }
    /// Matches the logger's conditional fragment extraction, not reassembly semantics.
    pub fn fragment_raw(&self) -> Option<u8> {
        (self.flags() & 0x40 != 0).then(|| (self.raw[7] >> 4) & 7)
    }
}

/// Initial NOP bytes observed at 0x100219ae4, before transport finalization.
pub fn nop_template() -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[2] = 12;
    bytes
}

/// Initial RESET bytes observed at 0x1002104bc; no device/session policy implied.
pub fn reset_template() -> [u8; 16] {
    let mut bytes = nop_template();
    bytes[4] = 1;
    bytes
}

/// MAP constructor's initial buffer (0x100215e70), before population/finalization.
/// The zero bitmap is not a validated acknowledgment or valid session state.
pub fn map_template() -> [u8; 144] {
    let mut bytes = [0; 144];
    bytes[2] = 0x8c;
    bytes[4] = 3;
    bytes
}

/// TRANS constructor wire layout recovered at 0x100226894.
///
/// `byte16` and `body_flags` deliberately keep their unresolved semantics raw.
/// The vendor combines inherited flags with optional bits 1 and 2 before storing
/// this word. The caller supplies that combined word. No transport counter or
/// session/acknowledgment policy is applied by this constructor.
pub fn transaction_template(
    byte16: u8,
    selector: [u8; 2],
    body_flags: u16,
    counter: u64,
) -> Result<[u8; 32], Error> {
    if selector[0] > 31 || selector[1] >= 8 {
        return Err(Error::InvalidSessionSelector {
            low5: selector[0],
            high3: selector[1],
        });
    }
    let mut bytes = [0; 32];
    bytes[2] = 28;
    bytes[4] = 2;
    bytes[8] = selector[0] | (selector[1] << 5);
    bytes[16] = byte16;
    bytes[18..20].copy_from_slice(&body_flags.to_le_bytes());
    bytes[24..32].copy_from_slice(&counter.to_be_bytes());
    Ok(bytes)
}

/// Applies the final header writes at 0x10022ea90..0x10022eaa8.
/// The caller supplies the current sender counter; some paths reuse it rather
/// than incrementing per packet, so counter lifecycle is intentionally not guessed.
pub fn apply_transport_counter(raw: &mut [u8], counter: u8) -> Result<(), Error> {
    if counter >= 8 {
        return Err(Error::InvalidTransportCounter(counter));
    }
    Packet::parse(raw)?;
    raw[0..2].fill(0);
    raw[5] = (raw[5] & 0xf8) | counter;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_constructor_goldens_establish_physical_vs_declared_lengths() {
        // Literal bytes reconstructed from the producers, independent of parser code.
        const RESET: [u8; 16] = [0, 0, 12, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        const NOP: [u8; 16] = [0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(reset_template(), RESET);
        assert_eq!(nop_template(), NOP);
        assert_eq!(Packet::parse(&RESET).unwrap().kind(), Kind::Reset);
        assert!(Packet::parse(&NOP).unwrap().payload().is_empty());
        let map = map_template();
        let parsed = Packet::parse(&map).unwrap();
        assert_eq!(parsed.kind(), Kind::Map);
        assert_eq!(parsed.payload(), &[0; 128]);
    }

    #[test]
    fn transaction_preserves_mixed_endianness_and_selector_constraints() {
        let bytes = transaction_template(0x6a, [17, 5], 0x2345, 0x0102030405060708).unwrap();
        assert_eq!(
            bytes,
            [
                0, 0, 28, 0, 2, 0, 0, 0, 0xb1, 0, 0, 0, 0, 0, 0, 0, 0x6a, 0, 0x45, 0x23, 0, 0, 0,
                0, 1, 2, 3, 4, 5, 6, 7, 8,
            ]
        );
        assert_eq!(Packet::parse(&bytes).unwrap().kind(), Kind::Transaction);
        assert!(transaction_template(0, [31, 7], 0, 0).is_ok());
        assert!(transaction_template(0, [32, 0], 0, 0).is_err());
        assert!(transaction_template(0, [0, 8], 0, 0).is_err());
    }

    #[test]
    fn finalization_preserves_flags_and_rejects_invalid_inputs_before_mutation() {
        let mut bytes = frame();
        let before = bytes.clone();
        assert!(apply_transport_counter(&mut bytes, 8).is_err());
        assert_eq!(bytes, before);
        bytes[5] = 0xf9;
        apply_transport_counter(&mut bytes, 6).unwrap();
        assert_eq!(&bytes[..2], &[0, 0]);
        assert_eq!(bytes[5], 0xfe);
        assert_eq!(&bytes[6..], &before[6..]);
        let mut malformed = vec![0xaa; 15];
        let before = malformed.clone();
        assert!(apply_transport_counter(&mut malformed, 0).is_err());
        assert_eq!(malformed, before);
    }

    fn frame() -> Vec<u8> {
        // Synthetic layout fixture, not a captured packet or a valid transmit command.
        vec![
            0xaa, 0xbb, 18, 0, 0xe4, 0x40, 0x23, 0x51, 0x9a, 0xcc, 0xdd, 2, 0x90, 0x91, 0x92, 0x93,
            7, 8, 1, 2, 3, 4,
        ]
    }

    #[test]
    fn decodes_offsets_preserving_uninterpreted_bits_and_bytes() {
        let bytes = frame();
        let p = Packet::parse(&bytes).unwrap();
        assert_eq!(p.kind(), Kind::Data);
        assert_eq!(p.flags(), 0x40);
        assert_eq!(p.block_or_offset_raw(), 0x123);
        assert_eq!(p.fragment_raw(), Some(5));
        assert_eq!(p.session_sequence_raw(), 0x9a);
        assert_eq!(p.extension(), &[7, 8]);
        assert_eq!(p.payload(), &[1, 2, 3, 4]);
        assert_eq!(p.raw(), &bytes);
        assert_eq!(p.header()[4], 0xe4);
        assert_eq!(p.aligned_stride(), 24);
    }

    #[test]
    fn preserves_unknown_kind_and_absent_fragment() {
        let mut b = frame();
        b[4] = 0x1f;
        b[5] = 0;
        let p = Packet::parse(&b).unwrap();
        assert_eq!(p.kind(), Kind::Unknown(15));
        assert_eq!(p.fragment_raw(), None);
    }

    #[test]
    fn rejects_truncation_trailing_data_and_impossible_extension() {
        let bytes = frame();
        for n in 0..bytes.len() {
            assert!(Packet::parse(&bytes[..n]).is_err());
        }
        let mut b = bytes.clone();
        b.push(0);
        assert!(matches!(
            Packet::parse(&b),
            Err(Error::LengthMismatch { .. })
        ));
        let mut b = bytes;
        b[11] = 255;
        assert!(matches!(
            Packet::parse(&b),
            Err(Error::InvalidExtensionLength { .. })
        ));
    }
}
