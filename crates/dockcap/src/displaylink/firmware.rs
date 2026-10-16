//! Borrowed ELLA/SPKG container parsing. Payloads remain opaque.
//!
//! Header validation: 0x1001fc958. TLV walk and known tag sizes: 0x1001fcda0.
//! This validates the recovered structure, not firmware authenticity or compatibility.

use std::fmt;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooShort,
    UnalignedLength(usize),
    BadMagic([u8; 4]),
    LengthMismatch {
        declared: u32,
        actual: usize,
    },
    TlvRange {
        start: usize,
        length: usize,
    },
    TruncatedTlv {
        offset: usize,
    },
    InvalidKnownTag {
        offset: usize,
        tag: u16,
        length: usize,
    },
    TooLarge {
        actual: usize,
        maximum: usize,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid ELLA firmware container: {self:?}")
    }
}
impl std::error::Error for Error {}

/// Raw tag identity; byte order is little endian, so 0x4452 is stored as `RD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tag<'a> {
    pub offset: usize,
    pub id: u16,
    pub value: &'a [u8],
}

impl<'a> Tag<'a> {
    /// Exact ASCII/UTF-8 decoding, with at most one trailing NUL removed.
    /// Raw bytes remain accessible, including malformed strings and embedded NULs.
    pub fn text(self) -> Result<&'a str, std::str::Utf8Error> {
        std::str::from_utf8(self.value.strip_suffix(&[0]).unwrap_or(self.value))
    }
}

#[derive(Debug)]
pub struct Firmware<'a> {
    bytes: &'a [u8],
    tlv_range: Range<usize>,
}

impl<'a> Firmware<'a> {
    /// Limits observed in this build's parser; the larger form requires an SF tag.
    pub const MAX_BYTES: usize = 0x6400000;
    pub const MAX_UNFRAGMENTED_BYTES: usize = 0x200000;

    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < 12 {
            return Err(Error::TooShort);
        }
        if bytes.len() % 4 != 0 {
            return Err(Error::UnalignedLength(bytes.len()));
        }
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != *b"ELLA" {
            return Err(Error::BadMagic(magic));
        }
        let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if u64::from(declared) != bytes.len() as u64 {
            return Err(Error::LengthMismatch {
                declared,
                actual: bytes.len(),
            });
        }
        let start = usize::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        let length = usize::from(u16::from_le_bytes([bytes[10], bytes[11]]));
        let end = start + length; // two u16 values cannot overflow usize on supported hosts
        if end > bytes.len() {
            return Err(Error::TlvRange { start, length });
        }
        let firmware = Self {
            bytes,
            tlv_range: start..end,
        };
        let mut pos = start;
        let mut fragmented = false;
        while pos < end {
            if end - pos < 4 {
                return Err(Error::TruncatedTlv { offset: pos });
            }
            let id = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let count = usize::from(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]));
            let stop = pos + 4 + count;
            let next = stop + (count & 1);
            if next > end {
                return Err(Error::TruncatedTlv { offset: pos });
            }
            let expected = match id {
                0x4452 => Some(8),
                0x4556 => Some(3),
                0x4c52 => Some(1),
                0x5346 => Some(8),
                _ => None,
            };
            if expected.is_some_and(|n| n != count) {
                return Err(Error::InvalidKnownTag {
                    offset: pos,
                    tag: id,
                    length: count,
                });
            }
            fragmented |= id == 0x5346;
            pos = next;
        }
        let maximum = if fragmented {
            Self::MAX_BYTES
        } else {
            Self::MAX_UNFRAGMENTED_BYTES
        };
        if bytes.len() > maximum {
            return Err(Error::TooLarge {
                actual: bytes.len(),
                maximum,
            });
        }
        Ok(firmware)
    }

    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
    pub fn tlv_range(&self) -> Range<usize> {
        self.tlv_range.clone()
    }

    /// Preserves order, duplicate tags, unknown IDs, and original byte slices.
    pub fn tags(&self) -> impl Iterator<Item = Tag<'a>> + '_ {
        let mut pos = self.tlv_range.start;
        std::iter::from_fn(move || {
            if pos >= self.tlv_range.end {
                return None;
            }
            let offset = pos;
            let id = u16::from_le_bytes([self.bytes[pos], self.bytes[pos + 1]]);
            let count = usize::from(u16::from_le_bytes([
                self.bytes[pos + 2],
                self.bytes[pos + 3],
            ]));
            pos += 4 + count + (count & 1);
            Some(Tag {
                offset,
                id,
                value: &self.bytes[offset + 4..offset + 4 + count],
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(tags: &[(u16, &[u8])]) -> Vec<u8> {
        let mut bytes = b"ELLA\0\0\0\0\x0c\0\0\0".to_vec();
        for &(tag, value) in tags {
            bytes.extend(tag.to_le_bytes());
            bytes.extend((value.len() as u16).to_le_bytes());
            bytes.extend(value);
            if value.len() % 2 != 0 {
                bytes.push(0);
            }
        }
        let tlv_len = (bytes.len() - 12) as u16;
        bytes[10..12].copy_from_slice(&tlv_len.to_le_bytes());
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        let length = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    #[test]
    fn preserves_unknown_duplicates_padding_and_invalid_text() {
        let bytes = container(&[
            (0x4452, b"EllaDock"),
            (0x9999, &[0xff]),
            (0x9999, b"a\0b\0"),
        ]);
        let fw = Firmware::parse(&bytes).unwrap();
        let tags: Vec<_> = fw.tags().collect();
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0].text().unwrap(), "EllaDock");
        assert!(tags[1].text().is_err());
        assert_eq!(tags[2].text().unwrap(), "a\0b");
        assert_eq!(tags[1].value, &[0xff]);
        assert_eq!(tags[2].offset, tags[1].offset + 6);
        assert_eq!(fw.bytes(), &bytes);
    }

    #[test]
    fn rejects_all_truncations_of_valid_container() {
        let bytes = container(&[(0x4452, b"EllaDock"), (0x4556, &[12, 3, 37])]);
        for len in 0..bytes.len() {
            assert!(Firmware::parse(&bytes[..len]).is_err());
        }
        assert!(Firmware::parse(&bytes).is_ok());
    }

    #[test]
    fn rejects_bad_magic_range_header_body_alignment_and_tag_sizes() {
        let valid = container(&[(0x4452, b"EllaDock")]);
        let mut bad = valid.clone();
        bad[0] = 0;
        assert!(matches!(Firmware::parse(&bad), Err(Error::BadMagic(_))));
        let mut bad = valid.clone();
        bad[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(matches!(Firmware::parse(&bad), Err(Error::TlvRange { .. })));
        let mut bad = valid.clone();
        bad[10..12].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            Firmware::parse(&bad),
            Err(Error::TruncatedTlv { .. })
        ));
        let mut bad = valid.clone();
        bad[14..16].copy_from_slice(&100u16.to_le_bytes());
        assert!(matches!(
            Firmware::parse(&bad),
            Err(Error::TruncatedTlv { .. })
        ));
        let bad = container(&[(0x4556, &[1, 2])]);
        assert!(matches!(
            Firmware::parse(&bad),
            Err(Error::InvalidKnownTag { .. })
        ));
        let mut bad = container(&[(0x9999, &[1])]);
        bad[10..12].copy_from_slice(&5u16.to_le_bytes());
        assert!(matches!(
            Firmware::parse(&bad),
            Err(Error::TruncatedTlv { .. })
        ));
    }

    #[test]
    fn larger_containers_require_valid_fragment_marker() {
        let mut bytes = container(&[(0x9999, &[0; 8])]);
        bytes.resize(Firmware::MAX_UNFRAGMENTED_BYTES + 4, 0);
        let length = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        assert!(matches!(
            Firmware::parse(&bytes),
            Err(Error::TooLarge { .. })
        ));
        bytes[12..14].copy_from_slice(&0x5346u16.to_le_bytes());
        assert!(Firmware::parse(&bytes).is_ok());
        bytes[14..16].copy_from_slice(&4u16.to_le_bytes());
        assert!(matches!(
            Firmware::parse(&bytes),
            Err(Error::InvalidKnownTag { .. })
        ));
    }
}
