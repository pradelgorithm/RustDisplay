//! Borrowed EDID validation and detailed-timing observations. Unknown encodings
//! stay explicit; this parser does not invent a fallback mode list.

use super::mode::{self, Timing};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("EDID needs complete128-byte blocks; got {0} bytes")]
    Length(usize),
    #[error("invalid EDID base-block signature")]
    Signature,
    #[error("EDID declares {needed} bytes, but only {actual} are available")]
    Extensions { needed: usize, actual: usize },
    #[error("EDID block {0} has an invalid checksum")]
    Checksum(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TimingIssue {
    #[error(transparent)]
    Timing(#[from] mode::Error),
    #[error("EDID version {0}.{1} has no implemented timing decoder")]
    Version(u8, u8),
    #[error("extension tag {0:#x} has no implemented timing decoder")]
    Extension(u8),
    #[error("CTA detailed-timing offset {0} is outside4..127")]
    CtaOffset(u8),
    #[error("DisplayID version {0:#04x} has no implemented decoder")]
    DisplayIdVersion(u8),
    #[error("DisplayID payload length {0} exceeds its EDID section")]
    DisplayIdLength(u8),
    #[error("DisplayID section checksum is invalid")]
    DisplayIdChecksum,
    #[error("DisplayID block header or payload is truncated")]
    DisplayIdBlockBounds,
    #[error("DisplayID tag {tag:#04x}, revision {revision:#04x} has no implemented decoder")]
    DisplayIdBlock { tag: u8, revision: u8 },
    #[error("DisplayID type-I length {0} is not a nonzero multiple of 20")]
    DisplayIdTimingLength(u8),
}

/// Offset refers to the original EDID. Unsupported extension/version records
/// retain their position and reason alongside successfully decoded timings.
#[derive(Clone, Debug)]
pub struct TimingObservation {
    pub offset: usize,
    pub preferred: bool,
    pub result: Result<Timing, TimingIssue>,
}

pub struct Edid<'a> {
    supplied: &'a [u8],
    complete: usize,
}

impl<'a> Edid<'a> {
    pub fn parse(supplied: &'a [u8]) -> Result<Self, Error> {
        if supplied.len() < 128 || supplied.len() % 128 != 0 {
            return Err(Error::Length(supplied.len()));
        }
        if supplied[..8] != [0, 255, 255, 255, 255, 255, 255, 0] {
            return Err(Error::Signature);
        }
        let complete = (usize::from(supplied[126]) + 1) * 128;
        if complete > supplied.len() {
            return Err(Error::Extensions {
                needed: complete,
                actual: supplied.len(),
            });
        }
        for (index, block) in supplied[..complete].chunks_exact(128).enumerate() {
            if block.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
                return Err(Error::Checksum(index));
            }
        }
        Ok(Self { supplied, complete })
    }

    /// Complete advertised base block and extensions, with no manufactured data.
    pub fn bytes(&self) -> &'a [u8] {
        &self.supplied[..self.complete]
    }
    /// Preserve any additional caller-supplied blocks outside the advertised EDID.
    pub fn supplied_bytes(&self) -> &'a [u8] {
        self.supplied
    }
    pub fn is_bridge_placeholder(&self) -> bool {
        self.supplied[8..12] == [0x3a, 0xd4, 0x9c, 7]
    }

    /// Display product name only. Never use a serial or arbitrary text
    /// descriptor as a fallback, or use this label for layout identity.
    pub fn product_name(&self) -> Option<&'a str> {
        self.text_descriptor(0xfc)
    }

    /// Available only to the identity hasher. Never expose this as a display name.
    pub(crate) fn serial_text(&self) -> Option<&'a str> {
        let serial = self.text_descriptor(0xff)?;
        let bytes = serial.as_bytes();
        (serial.len() >= 5
            && serial.bytes().any(|b| b.is_ascii_digit())
            && !bytes.iter().all(|b| *b == bytes[0])
            && !matches!(
                serial,
                "123456" | "12345678" | "123456789" | "1234567890" | "0123456789"
            ))
        .then_some(serial)
    }

    /// Base EDID numeric serial for monitors without a usable text descriptor.
    /// Repeated bytes and common factory defaults cannot identify a panel.
    pub(crate) fn numeric_serial(&self) -> Option<u32> {
        let bytes = self.bytes();
        if self.is_bridge_placeholder() || bytes[18] != 1 || bytes[19] > 4 {
            return None;
        }
        let raw = &bytes[12..16];
        let serial = u32::from_le_bytes(raw.try_into().ok()?);
        if raw.iter().all(|b| *b == raw[0])
            || matches!(serial, 1 | 0x12345678 | 0x01020304 | 0x04030201 | 12345678)
        {
            return None;
        }
        Some(serial)
    }

    fn text_descriptor(&self, tag: u8) -> Option<&'a str> {
        let bytes = self.bytes();
        if self.is_bridge_placeholder() || bytes[18] != 1 || bytes[19] > 4 {
            return None;
        }
        bytes[54..126].chunks_exact(18).find_map(|descriptor| {
            let text = descriptor.strip_prefix(&[0, 0, 0, tag, 0])?;
            let line = text.split(|&b| b == b'\n' || b == 0).next()?;
            if !line.iter().all(|b| (0x20..=0x7e).contains(b)) {
                return None;
            }
            let name = std::str::from_utf8(line).ok()?.trim();
            (!name.is_empty()).then_some(name)
        })
    }

    /// Recheck the entire advertised timing immediately before programming
    /// this connector. A resolution match alone does not establish support.
    pub(crate) fn supports_timing(&self, timing: Timing) -> bool {
        !self.is_bridge_placeholder()
            && (self.cta_1080p60() == Some(timing)
                || self
                    .detailed_timings()
                    .iter()
                    .any(|entry| entry.result.as_ref().is_ok_and(|t| *t == timing)))
    }

    pub(super) fn cta_1080p60(&self) -> Option<Timing> {
        if !self.advertises_1080p60() {
            return None;
        }
        // CTA VIC 16, progressive 16:9, positive sync on both axes.
        use super::mode::Axis;
        Timing::new(
            14850,
            Axis {
                active: 1920,
                blank: 280,
                front_porch: 88,
                sync_width: 44,
            },
            Axis {
                active: 1080,
                blank: 45,
                front_porch: 4,
                sync_width: 5,
            },
            true,
            true,
        )
        .ok()
    }

    /// CTA-861 Video Data Block only. A native bit is valid for VIC 16.
    /// Ignore vendor payloads, YCbCr 4:2:0-only lists and malformed blocks.
    fn advertises_1080p60(&self) -> bool {
        let bytes = self.bytes();
        if bytes[18] != 1 || bytes[19] > 4 {
            return false;
        }
        bytes[128..].chunks_exact(128).any(|block| {
            if block[0] != 2 || block[1] != 3 || !(4..=127).contains(&block[2]) {
                return false;
            }
            let mut data = &block[4..usize::from(block[2])];
            let mut found = false;
            while let Some((&tag, rest)) = data.split_first() {
                let len = usize::from(tag & 31);
                if len > rest.len() {
                    return false;
                }
                let (payload, remaining) = rest.split_at(len);
                if tag >> 5 == 2 {
                    found |= payload.iter().any(|&v| matches!(v, 16 | 144));
                }
                data = remaining;
            }
            found
        })
    }

    /// Base/CTA DTDs and DisplayID 1.2 type-I explicit timings. Standard,
    /// established and CTA short descriptors are not synthesized into timings.
    /// Unsupported encodings and malformed sections remain positioned issues.
    pub fn detailed_timings(&self) -> Vec<TimingObservation> {
        let bytes = self.bytes();
        if bytes[18] != 1 || bytes[19] > 4 {
            return vec![TimingObservation {
                offset: 18,
                preferred: false,
                result: Err(TimingIssue::Version(bytes[18], bytes[19])),
            }];
        }
        let mut observations = Vec::new();
        for offset in (54..126).step_by(18) {
            self.observe_descriptor(
                offset,
                offset == 54 && bytes[24] & 2 != 0,
                &mut observations,
            );
        }
        for offset in (128..self.complete).step_by(128) {
            let block = &bytes[offset..offset + 128];
            if block[0] == 0x70 {
                self.observe_displayid(offset, &mut observations);
                continue;
            }
            if block[0] != 2 {
                observations.push(TimingObservation {
                    offset,
                    preferred: false,
                    result: Err(TimingIssue::Extension(block[0])),
                });
                continue;
            }
            let start = usize::from(block[2]);
            if start == 0 {
                continue;
            }
            if !(4..127).contains(&start) {
                observations.push(TimingObservation {
                    offset: offset + 2,
                    preferred: false,
                    result: Err(TimingIssue::CtaOffset(block[2])),
                });
                continue;
            }
            for local in (start..=109).step_by(18) {
                self.observe_descriptor(offset + local, false, &mut observations);
            }
        }
        observations
    }

    fn observe_displayid(&self, offset: usize, out: &mut Vec<TimingObservation>) {
        let block = &self.supplied[offset..offset + 128];
        let issue = |out: &mut Vec<TimingObservation>, local, error| {
            out.push(TimingObservation {
                offset: offset + local,
                preferred: false,
                result: Err(error),
            })
        };
        if block[1] != 0x12 {
            issue(out, 1, TimingIssue::DisplayIdVersion(block[1]));
            return;
        }
        // Header bytes1..4, payload starts at5, followed by an independent
        // section checksum. Byte127 belongs to the enclosing EDID checksum.
        let end = 5 + usize::from(block[2]);
        if end > 126 {
            issue(out, 2, TimingIssue::DisplayIdLength(block[2]));
            return;
        }
        if block[1..=end]
            .iter()
            .fold(0u8, |sum, b| sum.wrapping_add(*b))
            != 0
        {
            issue(out, end, TimingIssue::DisplayIdChecksum);
            return;
        }
        let mut local = 5;
        while local < end {
            if end - local < 3 {
                issue(out, local, TimingIssue::DisplayIdBlockBounds);
                break;
            }
            let tag = block[local];
            let revision = block[local + 1];
            let length = block[local + 2];
            let next = local + 3 + usize::from(length);
            if next > end {
                issue(out, local, TimingIssue::DisplayIdBlockBounds);
                break;
            }
            if tag != 3 || revision > 1 {
                issue(out, local, TimingIssue::DisplayIdBlock { tag, revision });
            } else if length == 0 || length % 20 != 0 {
                issue(out, local + 2, TimingIssue::DisplayIdTimingLength(length));
            } else {
                for start in (local + 3..next).step_by(20) {
                    let timing: &[u8; 20] = block[start..start + 20].try_into().unwrap();
                    out.push(TimingObservation {
                        offset: offset + start,
                        preferred: timing[3] & 0x80 != 0,
                        result: Timing::from_displayid_type_i(timing).map_err(TimingIssue::from),
                    });
                }
            }
            local = next;
        }
    }

    fn observe_descriptor(&self, offset: usize, preferred: bool, out: &mut Vec<TimingObservation>) {
        let descriptor: &[u8; 18] = self.supplied[offset..offset + 18].try_into().unwrap();
        // Zero clock marks a non-timing monitor descriptor or CTA padding.
        if descriptor[..2] == [0, 0] {
            return;
        }
        out.push(TimingObservation {
            offset,
            preferred,
            result: Timing::from_edid_descriptor(descriptor).map_err(TimingIssue::from),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const DTD: [u8; 18] = [
        2, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0, 0xfd, 0x1e, 0x11, 0, 0,
        0x1e,
    ];

    fn fix(block: &mut [u8]) {
        block[127] = 0;
        block[127] = 0u8.wrapping_sub(block.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    }
    fn sample() -> Vec<u8> {
        let mut bytes = vec![0; 384];
        bytes[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        bytes[18..20].copy_from_slice(&[1, 4]);
        bytes[24] = 2;
        bytes[54..72].copy_from_slice(&DTD);
        bytes[126] = 2;
        bytes[128..132].copy_from_slice(&[2, 3, 4, 0]);
        bytes[132..150].copy_from_slice(&DTD);
        bytes[256] = 0x70; // Preserve unsupported DisplayID coverage explicitly.
        for block in bytes.chunks_exact_mut(128) {
            fix(block);
        }
        bytes
    }

    #[test]
    fn efficiency_requires_a_valid_video_block_or_detailed_timing() {
        use crate::displaylink::preset::Preset;
        for (data, supported) in [
            ([0x41, 16, 0, 0], true),
            ([0x42, 4, 144, 0], true),
            ([0x61, 16, 0, 0], false),
            ([0xe2, 14, 16, 0], false),
            ([0x41, 16, 0x43, 0], false),
            ([0x41, 31, 0, 0], false),
        ] {
            let mut bytes = sample();
            bytes[54..72].fill(0);
            bytes[130] = 8;
            bytes[132..150].fill(0);
            bytes[132..136].copy_from_slice(&data);
            fix(&mut bytes[..128]);
            fix(&mut bytes[128..256]);
            let edid = Edid::parse(&bytes).unwrap();
            let plan = Preset::Efficiency.plan(&edid, 0);
            assert_eq!(plan.is_some(), supported);
            assert_eq!(
                edid.supports_timing(Timing::from_edid_descriptor(&DTD).unwrap()),
                supported
            );
            let mut other_clock = DTD;
            other_clock[0] += 1;
            assert!(!edid.supports_timing(Timing::from_edid_descriptor(&other_clock).unwrap()));
            if let Some(plan) = plan {
                assert_eq!(plan.timing, Timing::from_edid_descriptor(&DTD).unwrap());
                assert_eq!((plan.fps, plan.hidpi_width), (60, None));
            }
            assert!(Preset::Efficiency.plan(&edid, 2).is_none());
            assert!(Preset::Quality.plan(&edid, 0).is_none());
        }
    }

    #[test]
    fn product_name_uses_only_printable_base_block_name_descriptors() {
        let mut bytes = sample();
        bytes[72..77].copy_from_slice(&[0, 0, 0, 0xff, 0]);
        bytes[77..90].copy_from_slice(b"SERIAL NUMBER");
        bytes[90..95].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        for (text, expected) in [
            (&b" M28U  \n     "[..], Some("M28U")),
            (b"Full Name 123", Some("Full Name 123")),
            (b"             ", None),
            (b"Injected\rText", None),
            (b"\xffName        ", None),
        ] {
            bytes[95..108].copy_from_slice(text);
            fix(&mut bytes[..128]);
            assert_eq!(Edid::parse(&bytes).unwrap().product_name(), expected);
        }
    }

    #[test]
    fn complete_inventory_keeps_timings_offsets_preference_and_unknown_extensions() {
        let mut bytes = sample();
        bytes.extend_from_slice(&[0xab; 128]); // Extra source bytes are retained separately.
        let edid = Edid::parse(&bytes).unwrap();
        assert_eq!(edid.bytes().len(), 384);
        assert_eq!(edid.supplied_bytes(), bytes);
        let observations = edid.detailed_timings();
        assert_eq!(observations.len(), 3);
        assert_eq!(observations[0].offset, 54);
        assert!(observations[0].preferred);
        assert_eq!(
            observations[0].result.as_ref().unwrap().dimensions(),
            (1920, 1080)
        );
        assert_eq!(observations[1].offset, 132);
        assert!(!observations[1].preferred);
        assert_eq!(observations[2].offset, 257);
        assert_eq!(
            observations[2].result,
            Err(TimingIssue::DisplayIdVersion(0))
        );
    }

    #[test]
    fn boundaries_checksums_and_invalid_cta_do_not_erase_valid_base_timing() {
        let bytes = sample();
        for length in 0..bytes.len() {
            assert!(Edid::parse(&bytes[..length]).is_err());
        }
        for index in 0..3 {
            let mut broken = bytes.clone();
            broken[index * 128 + 100] ^= 1;
            assert!(matches!(Edid::parse(&broken),Err(Error::Checksum(i)) if i==index));
        }
        let mut bad_cta = bytes;
        bad_cta[130] = 1;
        fix(&mut bad_cta[128..256]);
        let observations = Edid::parse(&bad_cta).unwrap().detailed_timings();
        assert!(observations[0].result.is_ok());
        assert_eq!(observations[1].result, Err(TimingIssue::CtaOffset(1)));
    }
    // Synthetic type-I record:4K120, +H/+V, 16:9, with a clock whose
    // high word is essential. No monitor identity or EDID binary is embedded.
    fn type_i() -> [u8; 20] {
        let mut d = [0; 20];
        d[..3].copy_from_slice(&109774u32.to_le_bytes()[..3]);
        d[3] = 0x84; // Preferred16:9, progressive, no stereo.
        for (i, value) in [3839u16, 159, 0x802f, 31, 2159, 126, 0x8002, 4]
            .into_iter()
            .enumerate()
        {
            d[4 + i * 2..6 + i * 2].copy_from_slice(&value.to_le_bytes());
        }
        d
    }
    fn displayid(payload: &[u8]) -> Vec<u8> {
        let mut bytes = sample();
        let block = &mut bytes[256..384];
        block.fill(0);
        block[..5].copy_from_slice(&[0x70, 0x12, payload.len() as u8, 0, 0]);
        block[5..5 + payload.len()].copy_from_slice(payload);
        fix_displayid(block);
        bytes
    }
    fn fix_displayid(block: &mut [u8]) {
        let end = 5 + usize::from(block[2]);
        if end <= 126 {
            block[end] = 0;
            block[end] =
                0u8.wrapping_sub(block[1..end].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
        }
        fix(block);
    }
    fn last(bytes: &[u8]) -> TimingObservation {
        Edid::parse(bytes)
            .unwrap()
            .detailed_timings()
            .pop()
            .unwrap()
    }
    #[test]
    fn displayid_type_i_preserves_offsets_clock_geometry_and_transport_rejection() {
        let mut payload = vec![3, 1, 40];
        payload.extend_from_slice(&type_i());
        let mut second = type_i();
        second[3] = 4;
        payload.extend_from_slice(&second);
        let bytes = displayid(&payload);
        let observations = Edid::parse(&bytes).unwrap().detailed_timings();
        assert_eq!(observations.len(), 4);
        assert_eq!(observations[2].offset, 264);
        assert!(observations[2].preferred);
        assert_eq!(observations[3].offset, 284);
        assert!(!observations[3].preferred);
        let t = observations[2].result.as_ref().unwrap();
        assert_eq!(t.dimensions(), (3840, 2160));
        assert_eq!(t.pixel_clock_10khz(), 109775);
        assert_eq!(t.refresh_ratio(), (1097750000, 9148000));
        assert_eq!(t.horizontal().front_porch, 48);
        assert_eq!(t.vertical().front_porch, 3);
        assert_eq!(
            t.ridge_set_mode_body(1, 0, &[0; 6]),
            Err(mode::Error::RidgeClock)
        );
    }
    #[test]
    fn displayid_failures_keep_valid_base_and_exact_issue_position() {
        let mut payload = vec![3, 1, 20];
        payload.extend_from_slice(&type_i());
        let cases = [
            (2, 122, 258, TimingIssue::DisplayIdLength(122)),
            (1, 0x20, 257, TimingIssue::DisplayIdVersion(0x20)),
            (
                6,
                2,
                261,
                TimingIssue::DisplayIdBlock {
                    tag: 3,
                    revision: 2,
                },
            ),
            (7, 40, 261, TimingIssue::DisplayIdBlockBounds),
        ];
        for (local, value, offset, expected) in cases {
            let mut bytes = displayid(&payload);
            bytes[256 + local] = value;
            fix_displayid(&mut bytes[256..]);
            let observations = Edid::parse(&bytes).unwrap().detailed_timings();
            assert!(observations[0].result.is_ok());
            let observation = observations.last().unwrap();
            assert_eq!(observation.offset, offset);
            assert_eq!(observation.result, Err(expected));
        }
        let mut bytes = displayid(&payload);
        bytes[270] ^= 1;
        fix(&mut bytes[256..]); // Outer valid, inner invalid.
        assert_eq!(last(&bytes).result, Err(TimingIssue::DisplayIdChecksum));
        assert_eq!(last(&bytes).offset, 284);
        for len in [1, 2] {
            let bytes = displayid(&vec![3; len]);
            assert_eq!(last(&bytes).result, Err(TimingIssue::DisplayIdBlockBounds));
        }
        for len in [0, 19, 21] {
            let mut payload = vec![3, 1, len];
            payload.resize(3 + usize::from(len), 0);
            assert_eq!(
                last(&displayid(&payload)).result,
                Err(TimingIssue::DisplayIdTimingLength(len))
            );
        }
    }
    #[test]
    fn displayid_flags_and_geometry_are_not_decoded_as_edid_flags() {
        for flags in [0x14, 0x24, 0x44, 0x64, 0x09, 0x8f] {
            let mut d = type_i();
            d[3] = flags;
            assert_eq!(
                Timing::from_displayid_type_i(&d),
                Err(mode::Error::DisplayIdFlags(flags))
            );
        }
        for aspect in 0..=8 {
            // All defined aspect metadata, including unspecified.
            let mut d = type_i();
            d[3] = aspect;
            assert!(Timing::from_displayid_type_i(&d).is_ok());
        }
        // A representable clock lets us inspect wire polarity independently
        // of the high-clock rejection above. Aspect/preferred bits do not
        // select sync inversion; only the porch words' high bits do.
        let mut d = type_i();
        d[..3].copy_from_slice(&56700u32.wrapping_sub(1).to_le_bytes()[..3]);
        let body = Timing::from_displayid_type_i(&d)
            .unwrap()
            .ridge_set_mode_body(1, 0, &[0; 6])
            .unwrap();
        assert_eq!(&body[42..44], &0x0400u16.to_le_bytes());
        d[9] &= 0x7f;
        let body = Timing::from_displayid_type_i(&d)
            .unwrap()
            .ridge_set_mode_body(1, 0, &[0; 6])
            .unwrap();
        assert_eq!(&body[42..44], &0x0500u16.to_le_bytes());
        let mut d = type_i();
        d[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(
            Timing::from_displayid_type_i(&d),
            Err(mode::Error::Geometry("horizontal"))
        );
        let mut d = type_i();
        d[8..10].copy_from_slice(&0xffffu16.to_le_bytes());
        assert_eq!(
            Timing::from_displayid_type_i(&d),
            Err(mode::Error::Geometry("horizontal"))
        );
    }
}
