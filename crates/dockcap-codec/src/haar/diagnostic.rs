//! Offline Ridge strip decoder for codec-fidelity diagnostics, not a firmware emulator.
//! The bit parser and inverse transform are independent of the encoder. Dequantization
//! uses its single owned advertised decoder-step table. Firmware intermediate rounding,
//! clipping order, color management and physical scanout remain unverified.
use super::{Coefficients, RidgeProfile, Strip};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("unsupported or malformed Ridge strip header")]
    Header,
    #[error("invalid aligned strip coordinates")]
    Coordinates,
    #[error("invalid row offsets or bounded strip size")]
    Offsets,
    #[error("truncated coefficient stream at bit {0}")]
    Truncated(usize),
    #[error("missing bounded unary terminator")]
    Unary,
    #[error("significance extent exceeds 63")]
    Extent,
    #[error("nonzero stream padding")]
    Padding,
}

/// Explicit diagnostic assumptions; neither has been proved to match firmware.
#[derive(Clone, Copy, Debug)]
pub enum Rounding {
    Nearest,
    Floor,
}

pub struct DecodedStrip {
    pub pixels: [[u8; 4]; 1024],
    /// Dequantized wire-order coefficients, after entropy magnitude ceilings.
    pub blocks: [Coefficients; 16],
}

struct Bits<'a> {
    bytes: &'a [u8],
    cursor: usize,
}
impl Bits<'_> {
    fn bit(&mut self) -> Result<u32, Error> {
        let byte = self
            .bytes
            .get(self.cursor / 8)
            .ok_or(Error::Truncated(self.cursor))?;
        let bit = u32::from((byte >> (self.cursor % 8)) & 1);
        self.cursor += 1;
        Ok(bit)
    }
    fn field(&mut self, ceiling: u32, escape: bool) -> Result<(u32, u32), Error> {
        let mut count = 0;
        while count < ceiling && self.bit()? != 0 {
            count += 1;
        }
        if count == ceiling && !escape && self.bit()? != 0 {
            return Err(Error::Unary);
        }
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Ok((count, value))
    }
    fn coefficient(&mut self, ceiling: u32) -> Result<i32, Error> {
        let (count, value) = self.field(ceiling, true)?;
        if count == 0 {
            return Ok(0);
        }
        let magnitude = ((1 << (count - 1)) + (value >> 1)) as i32;
        Ok(if value & 1 == 0 {
            -magnitude
        } else {
            magnitude
        })
    }
    fn padding(mut self) -> Result<(), Error> {
        while self.cursor < self.bytes.len() * 8 {
            if self.bit()? != 0 {
                return Err(Error::Padding);
            }
        }
        Ok(())
    }
}

/// Decode bounded production bytes; rejects malformed input without panicking.
/// Alpha is not transmitted: diagnostic output always has alpha255.
pub fn decode_strip(
    profile: RidgeProfile,
    bytes: &[u8],
    rounding: Rounding,
) -> Result<DecodedStrip, Error> {
    if bytes.len() < 18 || bytes.len() > Strip::MAX_BYTES || bytes.len() % 2 != 0 {
        return Err(Error::Offsets);
    }
    if bytes[..2] != [1, 0x28] || bytes[6..10] != [0; 4] || bytes[14..16] != [0; 2] {
        return Err(Error::Header);
    }
    let word = |index| usize::from(u16::from_le_bytes([bytes[index], bytes[index + 1]]));
    if word(2) % 64 != 0 || word(4) % 16 != 0 {
        return Err(Error::Coordinates);
    }
    let (first, second) = (word(10), word(12));
    if first < 18 || second < first || second > bytes.len() || first % 2 != 0 || second % 2 != 0 {
        return Err(Error::Offsets);
    }
    let mut main = Bits {
        bytes: &bytes[16..first],
        cursor: 0,
    };
    let mut extents = [[0usize; 3]; 16];
    for block in &mut extents {
        for (plane, last) in block.iter_mut().enumerate() {
            let (count, residual) = main.field(6, false)?;
            let span = (1 << count) + residual;
            *last = if plane == 2 {
                64usize.checked_sub(span as usize).ok_or(Error::Extent)?
            } else {
                span as usize - 1
            };
            if *last > 63 {
                return Err(Error::Extent);
            }
        }
    }
    let mut quantized = [[[0i32; 64]; 3]; 16];
    let mut previous = [0; 3];
    for block in &mut quantized {
        for (plane, prediction) in block.iter_mut().zip(&mut previous) {
            *prediction += main.coefficient(10)?;
            plane[0] = *prediction;
        }
    }
    main.padding()?;
    for (row_index, row_bytes) in [&bytes[first..second], &bytes[second..]]
        .into_iter()
        .enumerate()
    {
        let mut ac = Bits {
            bytes: row_bytes,
            cursor: 0,
        };
        for block in row_index * 8..row_index * 8 + 8 {
            for plane in 0..3 {
                for coefficient in quantized[block][plane]
                    .iter_mut()
                    .take(extents[block][plane] + 1)
                    .skip(1)
                {
                    *coefficient = ac.coefficient(if plane == 2 { 9 } else { 10 })?;
                }
            }
        }
        ac.padding()?;
    }
    let blocks = quantized.map(|[cr, cb, y]| Coefficients {
        cr: std::array::from_fn(|i| cr[i] * profile.quantization_step(false, i)),
        cb: std::array::from_fn(|i| cb[i] * profile.quantization_step(false, i)),
        y: std::array::from_fn(|i| y[i] * profile.quantization_step(true, i)),
    });
    let mut pixels = [[0, 0, 0, 255]; 1024];
    for (block, coefficients) in blocks.iter().enumerate() {
        let decoded = reconstruct_block(coefficients, rounding);
        for (index, pixel) in decoded.into_iter().enumerate() {
            pixels[(block / 8 * 8 + index / 8) * 64 + block % 8 * 8 + index % 8] = pixel;
        }
    }
    Ok(DecodedStrip { pixels, blocks })
}

fn inverse(coefficients: &[i32; 64]) -> [f64; 64] {
    let mut spatial = [0.0; 64];
    spatial[0] = f64::from(coefficients[0]);
    let mut index = 1;
    for half in [1, 2, 4] {
        for (x0, y0) in [(half, 0), (0, half), (half, half)] {
            for rank in 0..half * half {
                let (x, y) = if half == 4 {
                    (
                        ((rank >> 2) & 1) | ((rank & 1) << 1),
                        ((rank >> 3) & 1) | (((rank >> 1) & 1) << 1),
                    )
                } else {
                    (rank % half, rank / half)
                };
                spatial[(y0 + y) * 8 + x0 + x] = f64::from(coefficients[index]);
                index += 1;
            }
        }
    }
    for half in [1, 2, 4] {
        let input = spatial;
        for y in 0..half {
            for x in 0..half {
                let ll = input[y * 8 + x];
                let horizontal = input[y * 8 + x + half];
                let vertical = input[(y + half) * 8 + x];
                let diagonal = input[(y + half) * 8 + x + half];
                let out = y * 16 + x * 2;
                spatial[out] = (ll + horizontal + vertical + diagonal) / 4.0;
                spatial[out + 1] = (ll - horizontal + vertical - diagonal) / 4.0;
                spatial[out + 8] = (ll + horizontal - vertical - diagonal) / 4.0;
                spatial[out + 9] = (ll - horizontal - vertical + diagonal) / 4.0;
            }
        }
    }
    spatial
}

/// Invert mathematical coefficients, with a stated intermediate rounding model.
/// Without quantization, exact integer transform samples round-trip under both.
pub fn reconstruct_block(coefficients: &Coefficients, rounding: Rounding) -> [[u8; 4]; 64] {
    let y = inverse(&coefficients.y);
    let cb = inverse(&coefficients.cb);
    let cr = inverse(&coefficients.cr);
    let integer = |value: f64| match rounding {
        Rounding::Nearest => value.round() as i32,
        Rounding::Floor => value.floor() as i32,
    };
    std::array::from_fn(|i| {
        let (y, cb, cr) = (integer(y[i]), integer(cb[i]), integer(cr[i]));
        let green = y - (cb + cr).div_euclid(4);
        [
            (green + cr).clamp(0, 255) as u8,
            green.clamp(0, 255) as u8,
            (green + cb).clamp(0, 255) as u8,
            255,
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::haar::{analyze_bgra_block, encode_strip};

    #[test]
    fn inverse_unquantized_color_transform_is_exact_for_full_range_noise() {
        let mut random = 0x12345678u32;
        for _ in 0..128 {
            let pixels = std::array::from_fn(|_| {
                let mut pixel = [0, 0, 0, 255];
                for channel in &mut pixel[..3] {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    *channel = random as u8;
                }
                pixel
            });
            let coefficients = analyze_bgra_block(&pixels);
            for rounding in [Rounding::Nearest, Rounding::Floor] {
                assert_eq!(reconstruct_block(&coefficients, rounding), pixels);
            }
        }
    }

    #[test]
    fn distinct_opaque_pixels_have_identical_production_bytes() {
        for profile in RidgeProfile::ALL {
            let black = [[0, 0, 0, 255]; 1024];
            let mut distinct = black;
            distinct[2][0] = 1;
            assert_ne!(black, distinct);
            assert_eq!(
                encode_strip(profile, 0, 0, &black).unwrap().as_bytes(),
                encode_strip(profile, 0, 0, &distinct).unwrap().as_bytes()
            );
        }
    }

    #[test]
    fn flat_primaries_decode_exactly_and_malformed_boundaries_are_tagged() {
        for pixel in [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 255, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
        ] {
            let strip = encode_strip(RidgeProfile::Balanced, 0, 0, &[pixel; 1024]).unwrap();
            assert_eq!(
                decode_strip(RidgeProfile::Balanced, strip.as_bytes(), Rounding::Nearest)
                    .unwrap()
                    .pixels,
                [pixel; 1024]
            );
            for length in 0..strip.as_bytes().len() {
                assert!(decode_strip(
                    RidgeProfile::Balanced,
                    &strip.as_bytes()[..length],
                    Rounding::Nearest
                )
                .is_err());
            }
            let mut invalid = strip.as_bytes().to_vec();
            invalid[10..12].copy_from_slice(&0xfffeu16.to_le_bytes());
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Offsets)
            ));
            let mut invalid = strip.as_bytes().to_vec();
            invalid[0] = 3;
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Header)
            ));
            let mut invalid = strip.as_bytes().to_vec();
            invalid[2] = 1;
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Coordinates)
            ));
            let mut invalid = strip.as_bytes().to_vec();
            invalid[16] = 0x7f;
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Unary)
            ));
            let mut invalid = strip.as_bytes().to_vec();
            invalid[16] = 0xbf;
            invalid[17] |= 0x1f;
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Extent)
            ));
            let mut invalid = strip.as_bytes().to_vec();
            *invalid.last_mut().unwrap() = 1;
            assert!(matches!(
                decode_strip(RidgeProfile::Balanced, &invalid, Rounding::Nearest),
                Err(Error::Padding)
            ));
        }
    }
}
