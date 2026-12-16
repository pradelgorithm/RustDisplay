//! Offline quality sweep. The observed arithmetic is for one unscaled branch
//! only. Equal color planes, coefficient rounding and sizing are RustDisplay
//! model assumptions. This tool never emits decoder commands or uses USB.
use dockcap_codec::{
    haar::{
        analyze_bgra_block,
        diagnostic::{reconstruct_block, Rounding},
    },
    RidgeProfile,
};
use dockcap_lab::{image_fixtures, image_metrics, ImageFixture};
use serde_json::json;

type Steps = [u16; 12];

/// Reconstruct positive quality inputs only. Zero has a separate special case.
fn curve(quality: u8) -> (Steps, Steps) {
    assert_ne!(quality, 0);
    let q = f64::from(quality);
    let t = (255.0 - q) / 255.0;
    let bands = |dc: u16, scale: f64, middle: f64, fine: f64| {
        let a = (16.0 * scale).trunc().powf(-0.573);
        let b = (256.0 * scale).trunc().powf(-0.573);
        let coarse = (b + (a - b) * q / 255.0).powf(-1.0 / 0.573);
        let mid = coarse * middle / 4.0;
        let high = mid * fine / 4.0;
        [
            f64::from(dc),
            coarse,
            coarse,
            2.0 * coarse,
            1.,
            mid,
            mid,
            2.0 * mid,
            1.,
            high,
            high,
            2.0 * high,
        ]
        .map(|v| v.round().clamp(1.0, 65535.0) as u16)
    };
    let luma = bands((15.0 + 49f64.powf(t)) as u16, 1., 2f64.powf(t), 2.);
    let chroma = bands(64, (3.0 * t).exp2(), 4., 8.);
    (luma, chroma)
}

fn matches(profile: RidgeProfile, (luma, chroma): (Steps, Steps)) -> bool {
    profile.decoder_words()[5..41]
        .chunks_exact(3)
        .enumerate()
        .all(|(i, triplet)| triplet == [chroma[i], chroma[i], luma[i]])
}

fn bits(value: i32, ceiling: usize) -> usize {
    let category =
        (value.unsigned_abs().checked_ilog2().map_or(0, |v| v + 1) as usize).min(ceiling);
    2 * category + usize::from(category < ceiling)
}

/// Unbounded first-pass size, with each of the three streams padded separately.
/// The model uses the current Rust rounding rules extended to arbitrary divisors.
fn model(fixture: &ImageFixture, (luma, chroma): (Steps, Steps)) -> (usize, [[u8; 4]; 1024]) {
    let mut pixels = [[0; 4]; 1024];
    let mut previous = [0; 3];
    let mut main = 0;
    let mut rows = [0; 2];
    for block in 0..16 {
        let index = |p: usize| (block / 8 * 8 + p / 8) * 64 + block % 8 * 8 + p % 8;
        let mut raw = analyze_bgra_block(&std::array::from_fn(|p| fixture.pixels[index(p)]));
        for (channel, plane) in [&mut raw.cr, &mut raw.cb, &mut raw.y]
            .into_iter()
            .enumerate()
        {
            let y = channel == 2;
            let steps = if y { luma } else { chroma };
            let mut last = 0;
            let mut ac = 0;
            let mut used = 0;
            for (i, v) in plane.iter_mut().enumerate() {
                let band = match i {
                    0..=3 => i,
                    4..=15 => 5 + (i - 4) / 4,
                    _ => 9 + (i - 16) / 16,
                };
                let step = i32::from(steps[band]);
                let value = if y && (16..=47).contains(&i) {
                    *v / step
                } else {
                    (*v + step / 2).div_euclid(step)
                };
                *v = value * step;
                if i == 0 {
                    let delta = value - previous[channel];
                    assert!(delta.unsigned_abs() <= 1023);
                    main += bits(delta, 10);
                    previous[channel] = value;
                } else {
                    let limit = if y { 9 } else { 10 };
                    assert!(value.unsigned_abs() < 1 << limit);
                    ac += bits(value, limit);
                    if value != 0 {
                        last = i;
                        used = ac;
                    }
                }
            }
            main += 2 * (if y { 64 - last } else { last + 1 }).ilog2() as usize + 1;
            rows[block / 8] += used;
        }
        for (p, pixel) in reconstruct_block(&raw, Rounding::Nearest)
            .into_iter()
            .enumerate()
        {
            pixels[index(p)] = pixel;
        }
    }
    let bytes = 18
        + [main, rows[0], rows[1]]
            .map(|n: usize| n.div_ceil(16) * 2)
            .iter()
            .sum::<usize>();
    (bytes, pixels)
}

fn main() {
    let fixtures = image_fixtures();
    for quality in 1..=255 {
        let (luma, chroma) = curve(quality);
        let models: Vec<_> = fixtures
            .iter()
            .filter(|f| {
                matches!(
                    f.name,
                    "fine_color_edges"
                        | "photo_like_synthetic_texture"
                        | "deterministic_noise"
                        | "saturated_noise_649"
                )
            })
            .map(|f| {
                let (bytes, pixels) = model(f, (luma, chroma));
                let error = image_metrics(&f.pixels, &pixels);
                json!({
                    "fixture": f.name,
                    "first_pass_bytes": bytes,
                    "mean_absolute_channel_error": error.mean_absolute_channel_error,
                    "max_channel_error": error.maximum_channel_error,
                })
            })
            .collect();
        let profiles: Vec<_> = RidgeProfile::ALL
            .into_iter()
            .filter(|&p| matches(p, (luma, chroma)))
            .map(RidgeProfile::id)
            .collect();
        let report = json!({
            "quality_input": quality, "luma": luma, "chroma": chroma,
            "profile_matches": profiles,
            "power_of_two_steps": luma.iter().chain(&chroma).all(|v|v.is_power_of_two()),
            "offline_nearest_model": models,
            "device_verified": false,
        });
        println!("{report}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockcap_codec::haar::{diagnostic::decode_strip, encode_strip};

    #[test]
    fn top_of_curve_matches_all_balanced_triplets_and_encoded_fixtures() {
        assert!(matches(RidgeProfile::Balanced, curve(255)));
        for fixture in image_fixtures() {
            let (bytes, pixels) = model(&fixture, curve(255));
            let strip = encode_strip(RidgeProfile::Balanced, 0, 0, &fixture.pixels).unwrap();
            assert_eq!(bytes, strip.original_bytes());
            let decoded =
                decode_strip(RidgeProfile::Balanced, strip.as_bytes(), Rounding::Nearest).unwrap();
            assert_eq!(pixels, decoded.pixels);
        }
    }

    #[test]
    fn lower_inputs_need_general_division_and_stay_in_range() {
        assert_eq!(curve(224).0, [16, 19, 19, 38, 1, 5, 5, 10, 1, 3, 3, 5]);
        let fixtures = image_fixtures();
        for q in 1..=255 {
            let steps = curve(q);
            assert!(!matches(RidgeProfile::ChromaDetail, steps));
            assert_eq!(matches(RidgeProfile::Balanced, steps), q >= 254);
            assert_eq!(
                steps.0.iter().chain(&steps.1).all(|x| x.is_power_of_two()),
                q >= 254
            );
            for fixture in &fixtures {
                assert!(model(fixture, steps).0 <= dockcap_codec::haar::Strip::MAX_BYTES);
            }
        }
    }
}
