//! EP02/EP84 control envelopes. These are distinct from the packet logger's
//! interpretation in `packet`. Source/protocol provenance is in the evidence index.

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("control envelope needs 16 header bytes, got {0}")]
    Header(usize),
    #[error("control envelope length {0} cannot be represented")]
    Length(usize),
    #[error("control envelope declares {declared} bytes, got {actual}")]
    Boundary { declared: usize, actual: usize },
}

#[derive(Debug, Clone, Copy)]
pub struct Envelope<'a> {
    raw: &'a [u8],
}

impl<'a> Envelope<'a> {
    pub fn split(raw: &'a [u8]) -> Result<(Self, &'a [u8]), Error> {
        if raw.len() < 16 {
            return Err(Error::Header(raw.len()));
        }
        let length = usize::from(u16::from_le_bytes([raw[2], raw[3]])) + 4;
        if length < 16 || length > raw.len() {
            return Err(Error::Boundary {
                declared: length,
                actual: raw.len(),
            });
        }
        Ok((Self::parse(&raw[..length])?, &raw[length..]))
    }
    pub fn parse(raw: &'a [u8]) -> Result<Self, Error> {
        if raw.len() < 16 {
            return Err(Error::Header(raw.len()));
        }
        let declared = usize::from(u16::from_le_bytes([raw[2], raw[3]])) + 4;
        if declared != raw.len() {
            return Err(Error::Boundary {
                declared,
                actual: raw.len(),
            });
        }
        Ok(Self { raw })
    }
    pub fn message_type(&self) -> u32 {
        u32::from_le_bytes(self.raw[4..8].try_into().unwrap())
    }
    pub fn identifier(&self) -> u16 {
        u16::from_le_bytes(self.raw[8..10].try_into().unwrap())
    }
    /// Explicit auxiliary word; it is not invariably body length in dwords.
    pub fn auxiliary(&self) -> u16 {
        u16::from_le_bytes(self.raw[10..12].try_into().unwrap())
    }
    pub fn sequence(&self) -> u32 {
        u32::from_le_bytes(self.raw[12..16].try_into().unwrap())
    }
    pub fn body(&self) -> &'a [u8] {
        &self.raw[16..]
    }
}

pub fn encode(
    message_type: u32,
    identifier: u16,
    auxiliary: u16,
    sequence: u32,
    body: &[u8],
) -> Result<Vec<u8>, Error> {
    let header = header(message_type, identifier, auxiliary, sequence, body.len())?;
    let mut raw = Vec::with_capacity(body.len() + header.len());
    raw.extend_from_slice(&header);
    raw.extend_from_slice(body);
    Ok(raw)
}

/// Construct the format-owned header without allocating or copying its body.
/// The caller may assemble a padded record directly into its bounded output.
pub(crate) fn header(
    message_type: u32,
    identifier: u16,
    auxiliary: u16,
    sequence: u32,
    body_len: usize,
) -> Result<[u8; 16], Error> {
    let stored = body_len
        .checked_add(12)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or(Error::Length(body_len))?;
    let mut raw = [0; 16];
    raw[2..4].copy_from_slice(&stored.to_le_bytes());
    raw[4..8].copy_from_slice(&message_type.to_le_bytes());
    raw[8..10].copy_from_slice(&identifier.to_le_bytes());
    raw[10..12].copy_from_slice(&auxiliary.to_le_bytes());
    raw[12..16].copy_from_slice(&sequence.to_le_bytes());
    Ok(raw)
}

/// Plaintext startup records, independently built from envelope fields. The first
/// two also match the recovered RESET and TRANS constructors byte for byte.
pub fn initialization() -> [Vec<u8>; 3] {
    let reset = encode(1, 0, 0, 0, &[]).unwrap();
    let mut channel = [0; 16];
    channel[0] = 5;
    channel[2] = 8;
    let open_hdcp = encode(2, 0x25, 0, 0, &channel).unwrap();
    channel[0] = 4;
    channel[2] = 0;
    let mut probe = encode(2, 4, 0, 0, &channel).unwrap();
    let mut payload = [0; 32];
    payload[0] = 0x14;
    payload[2] = 0x90;
    probe.extend_from_slice(&encode(4, 4, 10, 0, &payload).unwrap());
    [reset, open_hdcp, probe]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_crosschecks_independent_native_constructors() {
        let [reset, channel, probe] = initialization();
        assert_eq!(reset, super::super::packet::reset_template());
        assert_eq!(
            channel,
            super::super::packet::transaction_template(5, [5, 1], 8, 0).unwrap()
        );
        assert_eq!(probe.len(), 80);
        assert_eq!(
            &probe[..32],
            &super::super::packet::transaction_template(4, [4, 0], 0, 0).unwrap()
        );
        let envelope = Envelope::parse(&probe[32..]).unwrap();
        assert_eq!(
            (
                envelope.message_type(),
                envelope.identifier(),
                envelope.auxiliary()
            ),
            (4, 4, 10)
        );
        assert_eq!(envelope.body().len(), 32);
    }

    #[test]
    fn control_auxiliary_is_not_a_header_extension_and_length_is_checked() {
        let raw = encode(0x10203040, 0x1234, 0x5678, 0xaabbccdd, &[1, 2, 3]).unwrap();
        let frame = Envelope::parse(&raw).unwrap();
        assert_eq!(frame.message_type(), 0x10203040);
        assert_eq!(frame.identifier(), 0x1234);
        assert_eq!(frame.auxiliary(), 0x5678);
        assert_eq!(frame.sequence(), 0xaabbccdd);
        assert_eq!(frame.body(), &[1, 2, 3]);
        for length in 0..raw.len() {
            assert!(Envelope::parse(&raw[..length]).is_err());
        }
        let mut longer = raw.clone();
        longer.push(0);
        assert!(Envelope::parse(&longer).is_err());
        assert!(encode(0, 0, 0, 0, &vec![0; 65524]).is_err());
        assert_eq!(encode(0, 0, 0, 0, &vec![0; 65523]).unwrap().len(), 65539);
    }
}
