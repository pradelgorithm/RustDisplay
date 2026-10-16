//! Offline AF60/AF61 byte writes recovered from Manager17.0.24.
//! AF60: ARM64 VA0x100297f2c. AF61: VA0x1002984d0, lossless2-byte-rle-native.c.
//! Evidence: quality-native-raw24-encoder.json, ev_9239fdafae84289a362480893ee2fcecfe0eda55d0912cbdcb065a75f1898399.
//! ARM64 SHA256:67da2844993685d87eef41f959a9398df50df44331d2b76bc8666304ea08eaeb.
//! The native artifact's informal "raw24" name refers to its 24-bit byte address,
//! not a verified RGB24 pixel format. This preserves arbitrary supplied bytes;
//! applicability to Ridge/Dell video, routing and pixel layout remain unknown.
const ADDRESS_SPACE: usize = 1 << 24;
const HEADER: usize = 6;
const MAX_CHUNK: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("byte write at {address:#x} with {bytes} bytes exceeds the 24-bit address space")]
    AddressRange { address: u32, bytes: usize },
    #[error("byte-write encoded length overflow")]
    LengthOverflow,
    #[error("cannot allocate byte-write command buffer: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error("byte-write header truncated at offset {offset}: {remaining} bytes remain")]
    TruncatedHeader { offset: usize, remaining: usize },
    #[error("unsupported command header at offset {offset}")]
    Header { offset: usize },
    #[error("AF61 run pair truncated at offset {offset}: expanded {expanded} of {expected} bytes; {remaining} encoded bytes remain")]
    TruncatedRun {
        offset: usize,
        expanded: usize,
        expected: usize,
        remaining: usize,
    },
    #[error("AF61 run at offset {offset} expands {run} bytes beyond the {remaining} remaining command bytes")]
    RunOvershoot {
        offset: usize,
        run: usize,
        remaining: usize,
    },
    #[error("AF60 payload at offset {offset} needs {expected} bytes; {remaining} remain")]
    TruncatedPayload {
        offset: usize,
        expected: usize,
        remaining: usize,
    },
    #[error(
        "noncontiguous byte-write address at offset {offset}: expected {expected:#x}, found {actual:#x}"
    )]
    NonContiguous {
        offset: usize,
        expected: u32,
        actual: u32,
    },
    #[error("byte-write output needs {required} bytes, exceeding caller budget {maximum}")]
    Budget { required: usize, maximum: usize },
}

fn validate_range(address: u32, bytes: usize) -> Result<(), Error> {
    if address as usize >= ADDRESS_SPACE || bytes > ADDRESS_SPACE - address as usize {
        return Err(Error::AddressRange { address, bytes });
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Encoding {
    Raw,
    Rle,
    Adaptive,
}

fn count8(count: u8) -> usize {
    if count == 0 {
        MAX_CHUNK
    } else {
        usize::from(count)
    }
}

struct Runs<'a>(&'a [u8]);
impl Iterator for Runs<'_> {
    type Item = (usize, u8);
    fn next(&mut self) -> Option<Self::Item> {
        let value = *self.0.first()?;
        let length = self
            .0
            .iter()
            .position(|&byte| byte != value)
            .unwrap_or(self.0.len());
        self.0 = &self.0[length..];
        Some((length, value))
    }
}

fn payload_size(mode: Encoding, bytes: &[u8]) -> (bool, usize) {
    if matches!(mode, Encoding::Raw) {
        return (false, bytes.len());
    }
    let rle_bytes = Runs(bytes).count() * 2;
    let rle = matches!(mode, Encoding::Rle) || rle_bytes < bytes.len();
    (rle, if rle { rle_bytes } else { bytes.len() })
}

fn encode_with(address: u32, bytes: &[u8], mode: Encoding) -> Result<Vec<u8>, Error> {
    validate_range(address, bytes.len())?;
    // Forced RLE may expand each byte to two bytes. Charge the complete chosen
    // representation before allocating, not merely the uncompressed payload.
    let length = bytes.chunks(MAX_CHUNK).try_fold(0usize, |length, chunk| {
        length
            .checked_add(HEADER + payload_size(mode, chunk).1)
            .ok_or(Error::LengthOverflow)
    })?;
    let mut encoded = Vec::new();
    encoded.try_reserve_exact(length)?;
    let mut position = address;
    for payload in bytes.chunks(MAX_CHUNK) {
        let (rle, _) = payload_size(mode, payload);
        let address = position.to_be_bytes();
        encoded.extend_from_slice(&[
            0xaf,
            if rle { 0x61 } else { 0x60 },
            address[1],
            address[2],
            address[3],
            payload.len() as u8,
        ]);
        if rle {
            for (count, value) in Runs(payload) {
                encoded.extend_from_slice(&[count as u8, value]);
            }
        } else {
            encoded.extend_from_slice(payload);
        }
        position += payload.len() as u32;
    }
    Ok(encoded)
}

/// Encode `AF 60 address24BE count8 bytes...`; zero count means256 bytes.
/// Commands cover contiguous byte addresses. Empty input emits no command.
/// The full address range and representation expansion are checked before allocation.
pub fn encode(address: u32, bytes: &[u8]) -> Result<Vec<u8>, Error> {
    encode_with(address, bytes, Encoding::Raw)
}

/// Encode native AF61 byte RLE: the header states the expanded byte count,
/// followed by `(run_count8, value8)` pairs. Zero in either count means256.
/// Each command expands at most256 bytes and advances by expanded byte count.
/// Incompressible input can expand; this API deliberately always emits AF61.
pub fn encode_rle(address: u32, bytes: &[u8]) -> Result<Vec<u8>, Error> {
    encode_with(address, bytes, Encoding::Rle)
}

/// Host-side choice of AF60 versus AF61 independently per256-byte chunk.
/// Select RLE only when its pair payload is strictly smaller; ties use raw.
/// This explicit local size policy is not a claim about native selection policy.
pub fn encode_adaptive(address: u32, bytes: &[u8]) -> Result<Vec<u8>, Error> {
    encode_with(address, bytes, Encoding::Adaptive)
}

/// A decoded contiguous write. Empty streams carry no address on the wire.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodedWrite {
    pub address: Option<u32>,
    pub bytes: Vec<u8>,
    pub commands: usize,
}

struct Command<'a> {
    address: u32,
    expanded: usize,
    payload: Payload<'a>,
}
enum Payload<'a> {
    Raw(&'a [u8]),
    Rle(&'a [u8]),
}
impl Payload<'_> {
    fn append_to(self, bytes: &mut Vec<u8>) {
        match self {
            Self::Raw(payload) => bytes.extend_from_slice(payload),
            Self::Rle(pairs) => {
                for pair in pairs.chunks_exact(2) {
                    bytes.resize(bytes.len() + count8(pair[0]), pair[1]);
                }
            }
        }
    }
}
struct Reader<'a> {
    input: &'a [u8],
    offset: usize,
}
impl<'a> Reader<'a> {
    fn next(&mut self) -> Result<Option<Command<'a>>, Error> {
        let remaining = &self.input[self.offset..];
        if remaining.is_empty() {
            return Ok(None);
        }
        if remaining.len() < HEADER {
            return Err(Error::TruncatedHeader {
                offset: self.offset,
                remaining: remaining.len(),
            });
        }
        if remaining[0] != 0xaf || !matches!(remaining[1], 0x60 | 0x61) {
            return Err(Error::Header {
                offset: self.offset,
            });
        }
        let address = u32::from_be_bytes([0, remaining[2], remaining[3], remaining[4]]);
        let count = count8(remaining[5]);
        validate_range(address, count)?;
        let (payload, consumed) = if remaining[1] == 0x60 {
            let end = HEADER + count;
            let payload = remaining.get(HEADER..end).ok_or(Error::TruncatedPayload {
                offset: self.offset,
                expected: count,
                remaining: remaining.len() - HEADER,
            })?;
            (Payload::Raw(payload), end)
        } else {
            let mut end = HEADER;
            let mut expanded = 0;
            while expanded < count {
                let pair = remaining.get(end..end + 2).ok_or(Error::TruncatedRun {
                    offset: self.offset + end,
                    expanded,
                    expected: count,
                    remaining: remaining.len() - end,
                })?;
                let run = count8(pair[0]);
                if run > count - expanded {
                    return Err(Error::RunOvershoot {
                        offset: self.offset + end,
                        run,
                        remaining: count - expanded,
                    });
                }
                expanded += run;
                end += 2;
            }
            (Payload::Rle(&remaining[HEADER..end]), end)
        };
        self.offset += consumed;
        Ok(Some(Command {
            address,
            expanded: count,
            payload,
        }))
    }
}

/// Strictly decode one contiguous mixed AF60/AF61 byte-write stream. Rejects other opcodes,
/// truncation, gaps/overlaps and address wrap. Independent writes at unrelated
/// addresses are intentionally outside this API's contiguous-write contract.
/// Validation and caller budget checks complete before allocating output bytes.
/// The budget is not an expected length: detecting loss of whole commands
/// requires an external expected write length, which this primitive does not infer.
pub fn decode_contiguous(input: &[u8], maximum_output_bytes: usize) -> Result<DecodedWrite, Error> {
    let mut reader = Reader { input, offset: 0 };
    let mut first = None;
    let mut expected = None;
    let mut length = 0usize;
    let mut commands = 0;
    loop {
        let offset = reader.offset;
        let Some(command) = reader.next()? else {
            break;
        };
        if let Some(expected) = expected {
            if command.address != expected {
                return Err(Error::NonContiguous {
                    offset,
                    expected,
                    actual: command.address,
                });
            }
        }
        first.get_or_insert(command.address);
        expected = Some(command.address + command.expanded as u32);
        length = length
            .checked_add(command.expanded)
            .ok_or(Error::LengthOverflow)?;
        if length > maximum_output_bytes {
            return Err(Error::Budget {
                required: length,
                maximum: maximum_output_bytes,
            });
        }
        commands += 1;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length)?;
    // Only the format owner interprets headers, through the same bounded parser.
    // No command metadata vector or unbounded per-command allocation is retained.
    let mut reader = Reader { input, offset: 0 };
    while let Some(command) = reader.next()? {
        command.payload.append_to(&mut bytes);
    }
    Ok(DecodedWrite {
        address: first,
        bytes,
        commands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_scalar_layout_is_address_be24_and_unchanged_arbitrary_bytes() {
        assert_eq!(
            encode(0x123456, &[0, 0xaf, 0x60, 0xff]).unwrap(),
            [0xaf, 0x60, 0x12, 0x34, 0x56, 4, 0, 0xaf, 0x60, 0xff]
        );
        assert!(encode(0, &[]).unwrap().is_empty());
        assert_eq!(
            decode_contiguous(&[], 0).unwrap(),
            DecodedWrite {
                address: None,
                bytes: vec![],
                commands: 0
            }
        );
    }

    #[test]
    fn zero_means_256_and_each_chunk_advances_byte_addresses() {
        let bytes: Vec<_> = (0..513).map(|i| i as u8).collect();
        let encoded = encode(0x102030, &bytes).unwrap();
        assert_eq!(encoded.len(), 513 + 18);
        assert_eq!(&encoded[..6], &[0xaf, 0x60, 0x10, 0x20, 0x30, 0]);
        assert_eq!(&encoded[262..268], &[0xaf, 0x60, 0x10, 0x21, 0x30, 0]);
        assert_eq!(&encoded[524..], &[0xaf, 0x60, 0x10, 0x22, 0x30, 1, 0]);
        assert_eq!(
            decode_contiguous(&encoded, 513).unwrap(),
            DecodedWrite {
                address: Some(0x102030),
                bytes,
                commands: 3
            }
        );
    }

    #[test]
    fn roundtrip_varied_lengths_addresses_and_every_byte_value() {
        for length in [1, 2, 3, 255, 256, 257, 511, 512, 513, 4097] {
            let bytes: Vec<_> = (0..length).map(|i| ((i * 37) ^ (i >> 3)) as u8).collect();
            for address in [0, 0x123456, (ADDRESS_SPACE - length) as u32] {
                for encoded in [
                    encode(address, &bytes),
                    encode_rle(address, &bytes),
                    encode_adaptive(address, &bytes),
                ] {
                    let decoded = decode_contiguous(&encoded.unwrap(), length).unwrap();
                    assert_eq!(decoded.address, Some(address));
                    assert_eq!(decoded.bytes, bytes);
                    assert_eq!(decoded.commands, length.div_ceil(256));
                }
            }
        }
    }

    #[test]
    fn native_rle_layout_zero_counts_and_expanded_address_advance() {
        assert_eq!(
            encode_rle(0x123456, &[9, 9, 9, 2, 2, 0xaf]).unwrap(),
            [0xaf, 0x61, 0x12, 0x34, 0x56, 6, 3, 9, 2, 2, 1, 0xaf]
        );
        assert_eq!(
            encode_rle(0x123456, &[7; 257]).unwrap(),
            [0xaf, 0x61, 0x12, 0x34, 0x56, 0, 0, 7, 0xaf, 0x61, 0x12, 0x35, 0x56, 1, 1, 7]
        );
        assert_eq!(
            decode_contiguous(&[0xaf, 0x61, 0xff, 0xff, 0, 0, 0, 7], 256)
                .unwrap()
                .bytes,
            [7; 256]
        );
        assert!(encode_rle(0, &[]).unwrap().is_empty());
        assert!(encode_adaptive(0, &[]).unwrap().is_empty());
        assert!(matches!(
            encode_rle(0xffffff, &[1, 1]),
            Err(Error::AddressRange { .. })
        ));
        assert!(matches!(
            encode_adaptive(0xffffff, &[1, 1]),
            Err(Error::AddressRange { .. })
        ));
    }

    #[test]
    fn adaptive_choice_is_per_chunk_and_ties_preserve_raw() {
        let mut bytes = vec![7; 256];
        bytes.extend(0..=255);
        let adaptive = encode_adaptive(0, &bytes).unwrap();
        assert_eq!(adaptive.len(), 270);
        assert_eq!(&adaptive[..8], &[0xaf, 0x61, 0, 0, 0, 0, 0, 7]);
        assert_eq!(&adaptive[8..14], &[0xaf, 0x60, 0, 1, 0, 0]);
        assert_eq!(decode_contiguous(&adaptive, 512).unwrap().bytes, bytes);
        assert_eq!(
            encode_adaptive(0, &[7, 7]).unwrap(),
            encode(0, &[7, 7]).unwrap()
        );
        assert_eq!(encode_rle(0, &bytes).unwrap().len(), 526);
        assert_eq!(encode(0, &bytes).unwrap().len(), 524);
    }

    #[test]
    fn rle_pairs_are_bounded_and_validate_before_output_allocation() {
        for bytes in [&[7; 256][..], &[1, 2, 2, 3, 3, 3][..]] {
            let encoded = encode_rle(0, bytes).unwrap();
            for end in 1..encoded.len() {
                assert!(decode_contiguous(&encoded[..end], bytes.len()).is_err());
            }
        }
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x61, 0, 0, 0, 1, 0, 7], 1),
            Err(Error::RunOvershoot {
                run: 256,
                remaining: 1,
                ..
            })
        ));
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x61, 0, 0, 0, 0, 255, 7, 2, 8], 256),
            Err(Error::RunOvershoot {
                run: 2,
                remaining: 1,
                ..
            })
        ));
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x61, 0, 0, 0, 0, 255, 7, 1], 256),
            Err(Error::TruncatedRun {
                expanded: 255,
                remaining: 1,
                ..
            })
        ));
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x61, 0, 0, 0, 0, 0, 7], 255),
            Err(Error::Budget {
                required: 256,
                maximum: 255
            })
        ));
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x61, 0xff, 0xff, 0xff, 2, 2, 7], 2),
            Err(Error::AddressRange { .. })
        ));
    }

    #[test]
    fn representative_compression_fixtures_preserve_all_bytes() {
        let flat = vec![17; 4096];
        let alternating: Vec<_> = (0..4096).map(|i| (i % 2) as u8).collect();
        let mixed: Vec<_> = (0..4096)
            .map(|i| if i < 2048 { 0 } else { i as u8 })
            .collect();
        for (name, bytes, expected) in [
            ("flat", flat, (4192, 128, 128)),
            ("alternating", alternating, (4192, 8288, 4192)),
            ("mixed", mixed, (4192, 4208, 2160)),
        ] {
            let raw = encode(0, &bytes).unwrap();
            let rle = encode_rle(0, &bytes).unwrap();
            let adaptive = encode_adaptive(0, &bytes).unwrap();
            assert_eq!((raw.len(), rle.len(), adaptive.len()), expected);
            for encoded in [&raw, &rle, &adaptive] {
                assert_eq!(
                    decode_contiguous(encoded, bytes.len()).unwrap().bytes,
                    bytes
                );
            }
            println!("AF61 fixture={name} source_bytes={} raw_bytes={} rle_bytes={} adaptive_bytes={} exact_roundtrip=true",bytes.len(),raw.len(),rle.len(),adaptive.len());
        }
    }

    #[test]
    fn independent_short_commands_are_valid_when_addresses_are_contiguous() {
        let encoded = [
            0xaf, 0x60, 0x12, 0x34, 0x56, 1, 0xab, 0xaf, 0x60, 0x12, 0x34, 0x57, 2, 0xaf, 0x60,
        ];
        assert_eq!(
            decode_contiguous(&encoded, 3).unwrap(),
            DecodedWrite {
                address: Some(0x123456),
                bytes: vec![0xab, 0xaf, 0x60],
                commands: 2,
            }
        );
    }

    #[test]
    fn rejects_address_wrap_before_allocating_and_enforces_output_budget() {
        assert!(validate_range(0, ADDRESS_SPACE).is_ok());
        assert!(matches!(
            validate_range(0, ADDRESS_SPACE + 1),
            Err(Error::AddressRange { .. })
        ));
        assert!(encode(0xffffff, &[17]).is_ok());
        assert!(matches!(
            encode(0xffffff, &[1, 2]),
            Err(Error::AddressRange { .. })
        ));
        assert!(matches!(
            encode(0x1000000, &[]),
            Err(Error::AddressRange { .. })
        ));
        let encoded = encode(0, &[1; 257]).unwrap();
        assert!(matches!(
            decode_contiguous(&encoded, 256),
            Err(Error::Budget {
                required: 257,
                maximum: 256
            })
        ));
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x60, 0xff, 0xff, 0xff, 2, 1, 2], 2),
            Err(Error::AddressRange { .. })
        ));
        let mut overlap = encoded.clone();
        overlap[265] = 0;
        overlap[266] = 255;
        assert!(matches!(
            decode_contiguous(&overlap, 257),
            Err(Error::NonContiguous { .. })
        ));
        let mut gap = encoded;
        gap[266] += 1;
        assert!(matches!(
            decode_contiguous(&gap, 257),
            Err(Error::NonContiguous { .. })
        ));
    }

    #[test]
    fn rejects_bad_opcodes_all_single_command_truncations_and_trailing_garbage() {
        for length in [1, 255, 256] {
            let encoded = encode(0, &vec![17; length]).unwrap();
            for end in 1..encoded.len() {
                assert!(decode_contiguous(&encoded[..end], length).is_err());
            }
            let mut invalid = encoded.clone();
            invalid[1] = 0x68;
            assert!(matches!(
                decode_contiguous(&invalid, length),
                Err(Error::Header { offset: 0 })
            ));
            let mut invalid = encoded;
            invalid.push(0xaf);
            assert!(matches!(
                decode_contiguous(&invalid, length),
                Err(Error::TruncatedHeader { remaining: 1, .. })
            ));
        }
        assert!(matches!(
            decode_contiguous(&[0xaf, 0x60, 0, 0, 0, 0], 256),
            Err(Error::TruncatedPayload {
                expected: 256,
                remaining: 0,
                ..
            })
        ));
    }
}
