//! Eight independent blocks per vector: no approximate arithmetic or pixel loss.
use super::{Plane, RidgeProfile};
use wide::{i16x8, CmpEq};

// The bitstream permits 9 magnitude bits for Y and 10 for chroma.
// Saturate all eight AC lanes here so the packer needs no per-token clamps.
#[inline]
pub(super) fn clamp_ac(value: i16x8, luma: bool) -> i16x8 {
    let max = if luma { 511 } else { 1023 };
    value.max(i16x8::splat(-max)).min(i16x8::splat(max))
}

pub(super) fn quantized_blocks(
    profile: RidgeProfile,
    pixels: &[[u8; 4]; 1024],
) -> [[Plane; 3]; 16] {
    let mut blocks: [[Plane; 3]; 16] = std::array::from_fn(|_| {
        std::array::from_fn(|_| Plane {
            values: [0; 64],
            last: 0,
        })
    });
    for row in 0..2 {
        let mut planes = [[i16x8::ZERO; 64]; 3];
        for position in 0..64 {
            let samples: [[u8; 4]; 8] = std::array::from_fn(|lane| {
                pixels[(row * 8 + position / 8) * 64 + lane * 8 + position % 8]
            });
            let green = i16x8::new(samples.map(|p| i16::from(p[1])));
            let red = i16x8::new(samples.map(|p| i16::from(p[2]))) - green;
            let blue = i16x8::new(samples.map(|p| i16::from(p[0]))) - green;
            // Preserve the established wire-plane names/order: cr, cb, y.
            planes[0][position] = blue;
            planes[1][position] = red;
            planes[2][position] = green + ((blue + red) >> 2);
        }
        for (channel, plane) in planes.iter().enumerate() {
            let luma = channel == 2;
            let quantizers = profile.quantizers(luma);
            let coefficients = super::super::transform(*plane);
            let mut last = i16x8::ZERO;
            let quantized: [i16x8; 64] = std::array::from_fn(|index| {
                // Each raw lane is a signed sum of at most 64 byte differences:
                // magnitude <= 16320. Profile construction also bounds the
                // rounding intermediate before admitting these 16-bit lanes.
                let mut value = quantizers[index].apply_lanes(coefficients[index]);
                if index != 0 {
                    value = clamp_ac(value, luma);
                }
                let zero = value.cmp_eq(i16x8::ZERO);
                last = zero.blend(last, i16x8::splat(index as i16));
                value
            });
            for group in 0..8 {
                let values = i16x8::transpose(std::array::from_fn(|i| quantized[group * 8 + i]));
                for (lane, value) in values.into_iter().enumerate() {
                    blocks[row * 8 + lane][channel].values[group * 8..group * 8 + 8]
                        .copy_from_slice(&value.to_array());
                }
            }
            for (lane, last) in last.to_array().into_iter().enumerate() {
                blocks[row * 8 + lane][channel].last = last as usize;
            }
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_quantization_matches_scalar_for_every_reachable_coefficient() {
        for profile in RidgeProfile::ALL {
            for luma in [false, true] {
                for quantizer in profile.quantizers(luma) {
                    for first in (-16_320i32..=16_320).step_by(8) {
                        let input = std::array::from_fn(|i| (first + i as i32).min(16_320) as i16);
                        assert_eq!(
                            quantizer.apply_lanes(i16x8::new(input)).to_array(),
                            input.map(|v| quantizer.apply(i32::from(v)) as i16)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn complete_vectorized_strips_match_scalar_bytes_for_both_profiles() {
        let mut random = 0x8712_3456u32;
        for case in 0..192 {
            let pixels = std::array::from_fn(|index| {
                let mut pixel = std::array::from_fn(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    if case % 3 == 0 {
                        if random & 1 == 0 {
                            0
                        } else {
                            255
                        }
                    } else {
                        random as u8
                    }
                });
                if case < 4 {
                    pixel = if (index / 8 + index / 64) % 2 == 0 {
                        [255, 0, 255, 0]
                    } else {
                        [0, 255, 0, 255]
                    };
                }
                pixel
            });
            for profile in RidgeProfile::ALL {
                let scalar = super::super::scalar_blocks(profile, &pixels);
                let vectors = quantized_blocks(profile, &pixels);
                for (a, b) in scalar.iter().zip(&vectors) {
                    for (a, b) in a.iter().zip(b) {
                        assert_eq!(a.values, b.values, "case={case} profile={profile}");
                        assert_eq!(a.last, b.last, "case={case} profile={profile}");
                    }
                }
                let scalar = super::super::encode_blocks(64, 16, &scalar).map(|s| s.bytes);
                let vectors = super::super::encode_blocks(64, 16, &vectors).map(|s| s.bytes);
                assert_eq!(scalar, vectors, "case={case} profile={profile}");
            }
        }
    }
}
