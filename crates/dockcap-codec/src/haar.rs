//! Offline 8-bit colour front end for Ridge's Haar video codec.
//!
//! Independently implemented from the mathematical transform and wire ordering
//! documented by the pinned Vino v3 publication (see the evidence index). This
//! serializes Ridge/Wide strips offline; it does not submit pixels to USB.

pub mod diagnostic;
mod strip;

use super::RidgeProfile;

pub use strip::{
    encode_solid_strip, encode_strip, encode_strip_reusing, Error, Strip, PACKING_NAME,
};

/// Unquantized wire-order coefficients for one 8×8 block. Alpha is ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coefficients {
    pub y: [i32; 64],
    pub cb: [i32; 64],
    pub cr: [i32; 64],
}

/// Convert row-major BGRA samples to the codec's reversible colour space, then
/// apply its three-level unnormalized Haar transform.
/// Fixed-size input bounds all arithmetic and requires no allocation.
pub fn analyze_bgra_block(pixels: &[[u8; 4]; 64]) -> Coefficients {
    // The published fixed-point construction multiplies every integer colour
    // sample by64, applies only sums/differences, then shifts coefficients by6.
    // Every intermediate remains divisible by64, including negative values, so
    // cancel both scales exactly before doing any transform arithmetic.
    let mut planes = [[0; 64]; 3];
    for (index, &[b, g, r, _]) in pixels.iter().enumerate() {
        let green = i32::from(g);
        let blue_delta = i32::from(b) - green;
        let red_delta = i32::from(r) - green;
        planes[0][index] = green + ((blue_delta + red_delta) >> 2);
        planes[1][index] = red_delta;
        planes[2][index] = blue_delta;
    }
    let [y, cb, cr] = planes.each_ref().map(transform);
    Coefficients { y, cb, cr }
}

// Emit detail bands directly in wire order while retaining only the smaller
// LL plane for the next level. This avoids copying three full 8x8 snapshots
// and then gathering the same detail coefficients in a separate pass.
fn transform<T>(samples: &[T; 64]) -> [T; 64]
where
    T: Copy + Default + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    let mut coefficients = [T::default(); 64];
    let mut ll4 = [T::default(); 16];
    for rank in 0..16 {
        // Fine bands use a 2x2 Morton traversal inside the 4x4 band.
        let source = ((rank & 1) << 1) | ((rank & 2) << 2) | ((rank & 4) >> 2) | ((rank & 8) >> 1);
        let start = source / 4 * 16 + source % 4 * 2;
        let [sum, horizontal, vertical, diagonal] = butterfly([
            samples[start],
            samples[start + 1],
            samples[start + 8],
            samples[start + 9],
        ]);
        ll4[source] = sum;
        coefficients[16 + rank] = horizontal;
        coefficients[32 + rank] = vertical;
        coefficients[48 + rank] = diagonal;
    }
    let mut ll2 = [T::default(); 4];
    for rank in 0..4 {
        let start = rank / 2 * 8 + rank % 2 * 2;
        let [sum, horizontal, vertical, diagonal] =
            butterfly([ll4[start], ll4[start + 1], ll4[start + 4], ll4[start + 5]]);
        ll2[rank] = sum;
        coefficients[4 + rank] = horizontal;
        coefficients[8 + rank] = vertical;
        coefficients[12 + rank] = diagonal;
    }
    coefficients[..4].copy_from_slice(&butterfly(ll2));
    coefficients
}

#[inline]
fn butterfly<T>([a, b, c, d]: [T; 4]) -> [T; 4]
where
    T: Copy + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    [a + b + c + d, a - b + c - d, a + b - c - d, a - b - c + d]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_quantizers_match_signed_division_for_every_valid_coefficient() {
        // Every raw coefficient is a signed sum of at most64 input channel
        // differences bounded by255. Exhaust the whole reachable numeric range
        // for every band, including negative ties and truncation toward zero.
        for profile in RidgeProfile::ALL {
            for (luma, quantizers) in [
                (false, profile.quantizers(false)),
                (true, profile.quantizers(true)),
            ] {
                for (index, quantizer) in quantizers.iter().enumerate() {
                    let divisor = profile.quantization_step(luma, index);
                    for value in -16_320..=16_320 {
                        let expected = if luma && (16..=47).contains(&index) {
                            value / divisor
                        } else {
                            (value + divisor / 2).div_euclid(divisor)
                        };
                        assert_eq!(quantizer.apply(value), expected);
                    }
                }
            }
        }
    }

    // Independent test-only form of the former scaled construction. Each pass
    // snapshots its input and writes the four quadrants directly; output order
    // is spelled out rather than reusing the production permutation loops.
    fn scaled_reference(mut samples: [i32; 64]) -> [i32; 64] {
        for side in [8, 4, 2] {
            let input = samples;
            let half = side / 2;
            for y in 0..half {
                for x in 0..half {
                    let [a, b, c, d] = [
                        input[y * 16 + x * 2],
                        input[y * 16 + x * 2 + 1],
                        input[y * 16 + x * 2 + 8],
                        input[y * 16 + x * 2 + 9],
                    ];
                    samples[y * 8 + x] = a + b + c + d;
                    samples[y * 8 + x + half] = a - b + c - d;
                    samples[(y + half) * 8 + x] = a + b - c - d;
                    samples[(y + half) * 8 + x + half] = a - b - c + d;
                }
            }
            assert!(samples.iter().all(|value| value % 64 == 0));
        }
        const ORDER: [usize; 64] = [
            0, 1, 8, 9, 2, 3, 10, 11, 16, 17, 24, 25, 18, 19, 26, 27, 4, 6, 20, 22, 5, 7, 21, 23,
            12, 14, 28, 30, 13, 15, 29, 31, 32, 34, 48, 50, 33, 35, 49, 51, 40, 42, 56, 58, 41, 43,
            57, 59, 36, 38, 52, 54, 37, 39, 53, 55, 44, 46, 60, 62, 45, 47, 61, 63,
        ];
        ORDER.map(|index| samples[index] >> 6)
    }

    #[test]
    fn unscaled_transform_matches_scaled_reference_for_random_and_extreme_pixels() {
        let mut random = 0x31415926u32;
        for case in 0..256 {
            let pixels = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    if case % 2 == 0 {
                        if random & 1 == 0 {
                            0
                        } else {
                            255
                        }
                    } else {
                        random as u8
                    }
                })
            });
            let reference_planes: [[i32; 64]; 3] = std::array::from_fn(|plane| {
                std::array::from_fn(|index| {
                    let [b, g, r, _] = pixels[index].map(i32::from);
                    64 * match plane {
                        0 => g + ((b + r - 2 * g) >> 2),
                        1 => r - g,
                        _ => b - g,
                    }
                })
            });
            let [y, cb, cr] = reference_planes.map(scaled_reference);
            assert_eq!(analyze_bgra_block(&pixels), Coefficients { y, cb, cr });
        }
    }

    #[test]
    fn uniform_primary_and_gray_blocks_have_only_dc() {
        // Expected DC values follow the colour equations directly; all Haar
        // differences in a constant plane must vanish at every scale.
        for (pixel, dc) in [
            ([255, 255, 255, 0], [16320, 0, 0]),
            ([0, 0, 255, 255], [4032, 16320, 0]),
            ([255, 0, 0, 17], [4032, 0, 16320]),
            ([0, 255, 0, 127], [8128, -16320, -16320]),
            ([0, 0, 0, 255], [0, 0, 0]),
        ] {
            let coefficients = analyze_bgra_block(&[pixel; 64]);
            for (plane, expected) in [&coefficients.y, &coefficients.cb, &coefficients.cr]
                .into_iter()
                .zip(dc)
            {
                assert_eq!(plane[0], expected);
                assert_eq!(plane[1..], [0; 63]);
            }
        }
    }

    #[test]
    fn alternating_axes_land_in_the_correct_fine_subband() {
        for axis in 0..3 {
            let pixels = std::array::from_fn(|index| {
                let (x, y) = (index % 8, index / 8);
                let white = match axis {
                    0 => x % 2,
                    1 => y % 2,
                    _ => (x + y) % 2,
                };
                [if white != 0 { 255 } else { 0 }; 4]
            });
            let coefficients = analyze_bgra_block(&pixels);
            assert_eq!(coefficients.y[0], 8160);
            for (i, &value) in coefficients.y.iter().enumerate().skip(1) {
                assert_eq!(
                    value,
                    if (16 + axis * 16..32 + axis * 16).contains(&i) {
                        -510
                    } else {
                        0
                    }
                );
            }
            assert_eq!(coefficients.cb, [0; 64]);
            assert_eq!(coefficients.cr, [0; 64]);
        }
    }

    #[test]
    fn impulse_checks_scaling_negative_flooring_and_morton_positions() {
        let mut pixels = [[0; 4]; 64];
        // A single red sample at x=2,y=0 exercises a non-row-major fine slot.
        pixels[2] = [0, 0, 255, 0];
        let coefficients = analyze_bgra_block(&pixels);
        assert_eq!(coefficients.cb[0], 255);
        assert_eq!(&coefficients.cb[1..4], &[255, 255, 255]);
        assert_eq!(coefficients.cb[4..8], [-255, 0, 0, 0]);
        assert_eq!(coefficients.cb[8..12], [255, 0, 0, 0]);
        assert_eq!(coefficients.cb[12..16], [-255, 0, 0, 0]);
        assert_eq!(coefficients.cb[20], 255);
        assert_eq!(coefficients.cb[36], 255);
        assert_eq!(coefficients.cb[52], 255);
        assert_eq!(coefficients.cb[16..].iter().filter(|&&v| v != 0).count(), 3);
    }
}
