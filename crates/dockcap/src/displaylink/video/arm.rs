//! Cold Ridge decoder configuration and its ten-record opening burst.

use super::{append, encode_frame, BgraSurface, Error, FrameKind};
use crate::displaylink::{auth, codec::RidgeProfile, wire};
use rand::RngCore;

/// Opaque host tokens covered by the video configuration's traffic MAC. They
/// contain no device key. Callers may supply fixed bytes for offline fixtures.
pub struct ArmTokens {
    pub stream: [[u8; 10]; 2],
    pub configuration: [[u8; 14]; 2],
}

impl ArmTokens {
    pub fn random() -> Result<Self, rand::Error> {
        let mut tokens = Self {
            stream: [[0; 10]; 2],
            configuration: [[0; 14]; 2],
        };
        for token in &mut tokens.stream {
            rand::rngs::OsRng.try_fill_bytes(token)?;
        }
        for token in &mut tokens.configuration {
            rand::rngs::OsRng.try_fill_bytes(token)?;
        }
        Ok(tokens)
    }
}

// Generate the decoder's Wide tables from their category boundaries rather
// than carrying a second independently maintained copy of the codebook.
fn table(index: usize) -> [u32; 47] {
    let count = [8, 9, 9, 3, 6][index];
    let mut words = [0; 47];
    for category in 1..=count {
        let power = 1u32 << category;
        let odd = 2 * power - 1;
        words[category * 2 - 1] = power * odd;
        words[24 + category * 2 - 1] = (power - 1) * odd;
    }
    let terminal = 1u32 << (count * 2 + 2);
    if index < 3 {
        words[count * 2] = terminal;
        words[24 + count * 2] = terminal - ((1 << (count + 2)) - 1);
    } else {
        // The two significance trees have a final bounded interval, rather
        // than the magnitude code's omitted-terminator escape.
        words[count * 2] = terminal - 1;
        words[count * 2 + 1] = terminal * 2;
        words[24 + count * 2] = terminal + 1 - (1 << (count + 2));
        words[24 + count * 2 + 1] = terminal * 2 - (1 << (count + 2));
    }
    words
}

/// Plaintext 1104-byte configuration for Ridge's 8-bit, layout4000 decoder.
/// The returned data is not a USB record and contains no session key.
pub fn decoder_configuration(
    profile: RidgeProfile,
    width: u16,
    height: u16,
    token: &[u8; 14],
) -> Result<Vec<u8>, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Surface);
    }
    let mut out = Vec::with_capacity(1104);
    for word in [
        0x18, 0x030b, 0x0204, 2, 2, width, height, 0x4000, 2, width, height, 0x4000, 0,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for index in 0..5 {
        out.extend_from_slice(&194u16.to_le_bytes());
        out.extend_from_slice(&((index as u16) << 8 | 0x0d).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        for word in table(index) {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    for word in profile.decoder_words() {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(token);
    Ok(out)
}

fn sealed(
    sub: u16,
    auxiliary: u16,
    sequence: u32,
    material: &[u8; 24],
    plaintext: &[u8],
) -> Result<Vec<u8>, Error> {
    let key = material[..16].try_into().unwrap();
    let nonce = material[16..].try_into().unwrap();
    let mut ciphertext = auth::crypt(key, nonce, sequence, plaintext)?;
    let tag = auth::traffic_tag(key, nonce, sequence, &ciphertext);
    ciphertext.extend_from_slice(&tag);
    Ok(wire::encode(4, sub, auxiliary, sequence, &ciphertext)?)
}

/// Offline assembly of one cold opening transfer. `material` is the downstream
/// traffic key16 followed by its derived video nonce8, already whitened by the
/// authentication layer. The ten-record arm and first frame are contiguous:
/// the transport must keep the stream continuous and include initial pixels
/// in the same first USB transfer as the complete arm prefix. Later chunks
/// may split the frame on full64KiB transfer boundaries.
///
/// This low-level builder neither sends bytes nor owns a live stream. Reusing
/// its bytes or resetting a running stream's cipher counters is the caller's
/// responsibility. It must not be used as a retry after partial hardware I/O.
pub fn encode_opening(
    profile: RidgeProfile,
    surface: &BgraSurface<'_>,
    connector: u8,
    material: &[u8; 24],
    tokens: &ArmTokens,
    max_output_bytes: usize,
) -> Result<Vec<u8>, Error> {
    if connector > 1 {
        return Err(Error::Connector);
    }
    let frame_budget = max_output_bytes
        .checked_sub(2560)
        .ok_or(Error::Budget(max_output_bytes))?;
    let frame = encode_frame(
        profile,
        surface,
        connector,
        0,
        FrameKind::Opening,
        frame_budget,
    )?;
    let mut out = Vec::with_capacity(2560 + frame.len());
    let h = u16::from(connector);
    for entry in 0..10 {
        let record = match entry {
            0 | 1 | 4 | 5 => {
                let (base, marker) = match entry {
                    0 => (8, 6),
                    1 => (24, 22),
                    4 => (0, 0),
                    _ => (16, 16),
                };
                let sub = base + h;
                let mut body = [0; 16];
                // The second announcement of each pair still names the first
                // stream/plane in its body; only the marker and outer sub move.
                let body_sub = if entry < 2 { 8 + h } else { h };
                body[..2].copy_from_slice(&body_sub.to_le_bytes());
                body[2..4].copy_from_slice(&(marker as u16).to_le_bytes());
                wire::encode(2, sub, 0, 0, &body)?
            }
            2 | 3 => {
                let mut body = [0; 16];
                body[..6].copy_from_slice(&[4, 0, 8, 4, 3, 0]);
                body[6..].copy_from_slice(&tokens.stream[entry - 2]);
                sealed(
                    if entry == 2 { 8 + h } else { 24 + h },
                    10,
                    (entry - 2) as u32,
                    material,
                    &body,
                )?
            }
            6 | 7 => {
                let mut body = [0; 16];
                body[0] = 10;
                body[2] = 4;
                body[11] = 16;
                wire::encode(4, if entry == 6 { h } else { 16 + h }, 4, 0, &body)?
            }
            _ => {
                let token = &tokens.configuration[entry - 8];
                let content = decoder_configuration(profile, surface.width, surface.height, token)?;
                sealed(
                    if entry == 8 { 8 + h } else { 24 + h },
                    14,
                    if entry == 8 { 2 } else { 71 },
                    material,
                    &content,
                )?
            }
        };
        append(&mut out, &record, max_output_bytes)?;
    }
    debug_assert_eq!(out.len(), 2560);
    append(&mut out, &frame, max_output_bytes)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_table_boundaries_match_published_protocol_values() {
        let config =
            decoder_configuration(RidgeProfile::Balanced, 1920, 1080, &[0x5a; 14]).unwrap();
        assert_eq!(config.len(), 1104);
        // Complete pre-refactor configuration golden, independently assembled
        // from its published words, including the original literal quantizer.
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(&config));
        assert_eq!(
            digest,
            "756e65b86b4c242ac12547231fb6753eecbb88f842492400d7eb9427c04472fb"
        );
        assert_eq!(&config[10..16], &[0x80, 7, 0x38, 4, 0, 0x40]);
        assert_eq!(&config[18..24], &config[10..16]);
        assert_eq!(&config[1090..], &[0x5a; 14]);
        assert_eq!(&config[1006..1010], &[82, 0, 10, 0]);
        let table_word = |index: usize, word: usize| {
            let offset = 26 + 196 * index + 8 + word * 4;
            u32::from_le_bytes(config[offset..offset + 4].try_into().unwrap())
        };
        // Captured boundary words establish both halves and both table families.
        for (index, word, expected) in [
            (0, 15, 130816),
            (0, 16, 262144),
            (0, 40, 261121),
            (1, 17, 523776),
            (1, 18, 1048576),
            (2, 42, 1046529),
            (3, 6, 255),
            (3, 7, 512),
            (3, 30, 225),
            (4, 12, 16383),
            (4, 13, 32768),
            (4, 36, 16129),
        ] {
            assert_eq!(table_word(index, word), expected);
        }
    }

    #[test]
    fn opening_is_one_contiguous_arm_plus_frame_with_expected_cipher_ranges() {
        for profile in RidgeProfile::ALL {
            let pixels = [0; 64 * 16 * 4];
            let surface = BgraSurface::new(64, 16, 256, &pixels).unwrap();
            let material = [0xa5; 24];
            let tokens = ArmTokens {
                stream: [[1; 10], [2; 10]],
                configuration: [[3; 14], [4; 14]],
            };
            let bytes = encode_opening(profile, &surface, 1, &material, &tokens, 65536).unwrap();
            let mut rest = &bytes[..];
            for (entry, (kind, sub, auxiliary, sequence, length)) in [
                (2, 9, 0, 0, 32),
                (2, 25, 0, 0, 32),
                (4, 9, 10, 0, 48),
                (4, 25, 10, 1, 48),
                (2, 1, 0, 0, 32),
                (2, 17, 0, 0, 32),
                (4, 1, 4, 0, 32),
                (4, 17, 4, 0, 32),
                (4, 9, 14, 2, 1136),
                (4, 25, 14, 71, 1136),
            ]
            .into_iter()
            .enumerate()
            {
                let (envelope, next) = wire::Envelope::split(rest).unwrap();
                assert_eq!(rest.len() - next.len(), length);
                assert_eq!(
                    (
                        envelope.message_type(),
                        envelope.identifier(),
                        envelope.auxiliary(),
                        envelope.sequence()
                    ),
                    (kind, sub, auxiliary, sequence)
                );
                if [2, 3, 8, 9].contains(&entry) {
                    let body = envelope.body();
                    let (ciphertext, tag) = body.split_at(body.len() - 16);
                    assert_eq!(
                        tag,
                        auth::traffic_tag(&[0xa5; 16], &[0xa5; 8], sequence, ciphertext)
                    );
                    let plaintext =
                        auth::crypt(&[0xa5; 16], &[0xa5; 8], sequence, ciphertext).unwrap();
                    if entry < 4 {
                        assert_eq!(&plaintext[..6], &[4, 0, 8, 4, 3, 0]);
                    } else {
                        assert_eq!(
                            plaintext,
                            decoder_configuration(
                                profile,
                                64,
                                16,
                                &tokens.configuration[entry - 8]
                            )
                            .unwrap()
                        );
                    }
                }
                rest = next;
            }
            assert_eq!(bytes.len() - rest.len(), 2560);
            let (image, _) = wire::Envelope::split(rest).unwrap();
            assert_eq!(image.identifier(), 1); // Opening clears the steady bit.
            let frame = encode_frame(profile, &surface, 1, 0, FrameKind::Opening, 65536).unwrap();
            assert_eq!(rest, frame);
            assert!(
                encode_opening(profile, &surface, 1, &material, &tokens, bytes.len() - 1).is_err()
            );
        }
    }
}
