//! Bound a single oversized strip without changing decoder state.
use super::{coefficient_token, encode_blocks, Error, Plane, RidgeProfile, Strip};

#[cold]
pub(super) fn fit(
    profile: RidgeProfile,
    x: u16,
    y: u16,
    blocks: &mut [[Plane; 3]; 16],
    length: usize,
) -> Result<Strip, Error> {
    let excess = length - Strip::MAX_BYTES;
    reduce(profile, blocks, excess);
    let mut result = encode_blocks(x, y, blocks)?;
    result.original_bytes = u16::try_from(length).map_err(|_| Error::Size(length))?;
    Ok(result)
}

fn reduce(profile: RidgeProfile, blocks: &mut [[Plane; 3]; 16], excess: usize) {
    // A code gets shorter just below each power of two. Prefer changes with
    // small inverse-transform energy: step * delta / sqrt(band support),
    // scaled by 8, with an additional factor of two to protect luminance.
    // Neither DC nor the last nonzero position may change, so the main
    // stream and the decoder's spatial predictors remain identical.
    let mut saved = [0usize; 2];
    for limit in [16, 32, 64, 128, 256] {
        for (block, planes) in blocks.iter_mut().enumerate() {
            for (channel, plane) in planes.iter_mut().enumerate() {
                let luma = channel == 2;
                let ceiling = if luma { 9 } else { 10 };
                for (i, value) in plane.values[..=plane.last].iter_mut().enumerate().skip(1) {
                    let old = i32::from(*value);
                    let magnitude = old.abs();
                    if magnitude < 2 {
                        continue;
                    }
                    let smaller = (1 << magnitude.ilog2()) - 1;
                    let weight = match i {
                        1..=3 => 1,
                        4..=15 => 2,
                        _ => 4,
                    } * if luma { 2 } else { 1 };
                    let cost = (magnitude - smaller) * profile.quantization_step(luma, i) * weight;
                    if cost > limit {
                        continue;
                    }
                    let new = old.signum() * smaller;
                    *value = new as i16;
                    let before = coefficient_token(old, ceiling).count;
                    let after = coefficient_token(new, ceiling).count;
                    saved[block / 8] += (before - after) as usize;
                    // Rows are padded separately to 16 bits. Only count full
                    // words saved in each, irrespective of the old padding.
                    if (saved[0] / 16 + saved[1] / 16) * 2 >= excess {
                        return;
                    }
                }
            }
        }
    }

    // Hard bound even for adversarial coefficients. At most 9 bits per AC,
    // two 1702-byte aligned rows, 198 bytes of main stream and 18 framing.
    // Keep every nonzero coefficient's sign and all three DC predictors.
    for plane in blocks.iter_mut().flatten() {
        for value in &mut plane.values[1..] {
            *value = (*value).clamp(-15, 15);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::haar::{
        diagnostic::{decode_strip, Rounding},
        encode_strip,
    };

    #[test]
    fn saturated_noise_rescues_only_oversized_strips() {
        let mut state = 0x1234_5678u32;
        let mut rescued = [0; 2];
        let mut maximum = 0;
        for _ in 0..1000 {
            let pixels = std::array::from_fn(|_| {
                let [b, g, r] = std::array::from_fn(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    (state as u8 & 1) * 255
                });
                [b, g, r, 255]
            });
            for (index, profile) in RidgeProfile::ALL.into_iter().enumerate() {
                let blocks = super::super::batch::quantized_blocks(profile, &pixels);
                let actual = encode_strip(profile, 64, 16, &pixels).unwrap();
                assert!(actual.as_bytes().len() <= Strip::MAX_BYTES);
                assert_eq!((actual.x(), actual.y()), (64, 16));
                match encode_blocks(64, 16, &blocks) {
                    Ok(original) => {
                        assert_eq!(actual.as_bytes(), original.as_bytes());
                        assert_eq!(actual.original_bytes(), original.as_bytes().len());
                    }
                    Err(Error::Size(len)) => {
                        assert_eq!(actual.original_bytes(), len);
                        maximum = maximum.max(len);
                        rescued[index] += 1;
                        for rounding in [Rounding::Nearest, Rounding::Floor] {
                            let decoded =
                                decode_strip(profile, actual.as_bytes(), rounding).unwrap();
                            for (input, output) in blocks.iter().zip(&decoded.blocks) {
                                for (channel, plane) in
                                    [&output.cr, &output.cb, &output.y].iter().enumerate()
                                {
                                    let source = &input[channel];
                                    let step = profile.quantization_step(channel == 2, 0);
                                    assert_eq!(plane[0], i32::from(source.values[0]) * step);
                                    assert_eq!(
                                        plane.iter().rposition(|v| *v != 0).unwrap_or(0),
                                        source.last
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        }
        assert_eq!(rescued, [0, 6]);
        assert_eq!(maximum, 4094);
    }

    #[test]
    fn even_maximal_ac_streams_fit_after_bounded_reduction() {
        let mut blocks = std::array::from_fn(|_| {
            std::array::from_fn(|channel| {
                let mut values = [if channel == 2 { 511 } else { -1023 }; 64];
                values[0] = 0;
                Plane { values, last: 63 }
            })
        });
        let Err(Error::Size(len)) = encode_blocks(0, 0, &blocks) else {
            panic!("expected overflow")
        };
        let strip = fit(RidgeProfile::Balanced, 0, 0, &mut blocks, len).unwrap();
        assert!(strip.as_bytes().len() <= 3620);
        assert_eq!(strip.original_bytes(), len);
        decode_strip(RidgeProfile::Balanced, strip.as_bytes(), Rounding::Nearest).unwrap();
    }
}
