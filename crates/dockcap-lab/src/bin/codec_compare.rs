//! Compare the actual Rust profiles on identical offline fixtures; never touches hardware.
use dockcap_codec::{
    haar::{
        analyze_bgra_block,
        diagnostic::{decode_strip, reconstruct_block, Rounding},
        encode_strip, Strip,
    },
    RidgeProfile,
};
use dockcap_lab::{image_fixtures, image_metrics, json_string, ImageFixture};
use std::{hint::black_box, time::Instant};

// Bound retained timing storage to1MiB; repetitions change CPU work, not fixture size.
const MAX_TIMING_BYTES: usize = 1024 * 1024;
const MAX_ITERATIONS: usize = MAX_TIMING_BYTES / std::mem::size_of::<f64>();

fn iterations() -> Result<usize, Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let count = match args.next().as_deref() {
        None => 200,
        Some("--iterations") => args
            .next()
            .ok_or("missing --iterations value")?
            .parse::<usize>()?,
        Some("--help" | "-h") => {
            println!("usage: codec_compare [--iterations 1..={MAX_ITERATIONS}]\nCompares balanced and experimental chroma-detail on the same offline pixels.");
            return Ok(0);
        }
        _ => return Err("usage: codec_compare [--iterations COUNT]".into()),
    };
    if args.next().is_some() || !(1..=MAX_ITERATIONS).contains(&count) {
        return Err(
            format!("iterations must be1..={MAX_ITERATIONS}, with no extra arguments").into(),
        );
    }
    Ok(count)
}

fn percentile(samples: &[f64], percent: usize) -> f64 {
    samples[(samples.len() * percent).div_ceil(100).saturating_sub(1)]
}

fn compare(
    fixture: &ImageFixture,
    profile: RidgeProfile,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let first = encode_strip(profile, 0, 0, black_box(&fixture.pixels));
    let first_us = started.elapsed().as_secs_f64() * 1_000_000.0;
    let strip = match first {
        Ok(strip) => strip,
        Err(error) => {
            println!("{{\"kind\":\"encode_failure\",\"fixture\":\"{}\",\"profile\":\"{}\",\"experimental\":{},\"first_encode_us\":{first_us:.6},\"error\":{},\"strip_limit_bytes\":{}}}",
                fixture.name,profile.id(),profile.is_experimental(),json_string(&error.to_string()),Strip::MAX_BYTES);
            return Ok(());
        }
    };
    let mut warm = Vec::new();
    warm.try_reserve_exact(count)?;
    for _ in 0..count {
        let started = Instant::now();
        let encoded = encode_strip(profile, 0, 0, black_box(&fixture.pixels))?;
        black_box(encoded.as_bytes());
        warm.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        // Drop is deliberately after the timer; report this scope explicitly.
        assert_eq!(
            encoded.as_bytes(),
            strip.as_bytes(),
            "immutable input encoding changed"
        );
    }
    warm.sort_by(f64::total_cmp);
    let (p50, p95, p99) = (
        percentile(&warm, 50),
        percentile(&warm, 95),
        percentile(&warm, 99),
    );
    println!("{{\"kind\":\"timing\",\"fixture\":\"{}\",\"profile\":\"{}\",\"experimental\":{},\"firmware_profile_acceptance\":\"unknown in this offline experiment\",\"original_bytes\":{},\"ac_reduced\":{},\"encoded_bytes\":{},\"raw_bgr_bytes\":3072,\"warm_samples\":{count},\"first_encode_us\":{first_us:.6},\"warm_p50_us\":{p50:.6},\"warm_p95_us\":{p95:.6},\"warm_p99_us\":{p99:.6}}}",
        fixture.name,profile.id(),profile.is_experimental(),strip.original_bytes(),strip.original_bytes() > Strip::MAX_BYTES,strip.as_bytes().len());
    for rounding in [Rounding::Nearest, Rounding::Floor] {
        let decoded = decode_strip(profile, strip.as_bytes(), rounding)?;
        let mut coefficient_mismatches = 0;
        for (block, dequantized) in decoded.blocks.iter().enumerate() {
            let original = std::array::from_fn(|index| {
                fixture.pixels[(block / 8 * 8 + index / 8) * 64 + block % 8 * 8 + index % 8]
            });
            let raw = analyze_bgra_block(&original);
            assert_eq!(
                reconstruct_block(&raw, rounding),
                original,
                "independent unquantized inverse must remain exact"
            );
            for (before, after) in [&raw.y, &raw.cb, &raw.cr].into_iter().zip([
                &dequantized.y,
                &dequantized.cb,
                &dequantized.cr,
            ]) {
                coefficient_mismatches += before.iter().zip(after).filter(|(a, b)| a != b).count();
            }
        }
        let metrics = image_metrics(&fixture.pixels, &decoded.pixels);
        println!("{{\"kind\":\"fidelity\",\"fixture\":\"{}\",\"profile\":\"{}\",\"rounding_assumption\":\"{rounding:?} after inverse Haar, then integer inverse color and RGB clipping\",\"pixel_mismatches\":{},\"channel_mismatches\":{},\"mean_absolute_channel_error\":{:.8},\"maximum_channel_error\":{},\"coefficient_mismatches\":{coefficient_mismatches},\"unquantized_inverse_exact\":true,\"hardware_rounding_verified\":false}}",
            fixture.name,profile.id(),metrics.pixel_mismatches,metrics.channel_mismatches,
            metrics.mean_absolute_channel_error,metrics.maximum_channel_error);
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let count = iterations()?;
    if count == 0 {
        return Ok(());
    }
    println!("{{\"kind\":\"scope\",\"pixels_per_fixture\":1024,\"channels_compared\":\"BGR; alpha not transmitted\",\"timing_scope\":\"actual Rust strip encode including allocation; excludes deallocation, fixture generation, decode, capture and USB\",\"cold_definition\":\"first encode per fixture/profile; process and CPU caches may already be warm\",\"warm_definition\":\"repeated same immutable fixture; nearest-rank percentiles\",\"warm_iterations\":{count},\"timing_sample_memory_limit_bytes\":{MAX_TIMING_BYTES},\"hardware_rounding_verified\":false,\"firmware_profile_acceptance\":\"unknown in this offline experiment\",\"rgb_lossless_claimed\":false,\"universal_winner_claimed\":false}}");
    let fixtures = image_fixtures();
    for (index, fixture) in fixtures.iter().enumerate() {
        let mut profiles = RidgeProfile::ALL;
        if index % 2 != 0 {
            profiles.reverse();
        }
        for profile in profiles {
            compare(fixture, profile, count)?;
        }
    }
    let black = fixtures
        .iter()
        .find(|fixture| fixture.name == "flat_black")
        .ok_or("missing black fixture")?;
    let one_blue = fixtures
        .iter()
        .find(|fixture| fixture.name == "one_blue_code")
        .ok_or("missing collision fixture")?;
    for profile in RidgeProfile::ALL {
        let collision = encode_strip(profile, 0, 0, &black.pixels)?.as_bytes()
            == encode_strip(profile, 0, 0, &one_blue.pixels)?.as_bytes();
        println!("{{\"kind\":\"collision\",\"profile\":\"{}\",\"distinct_rgb_inputs_identical_bytes\":{collision},\"witness\":\"opaque black versus blue0to1 at x2,y0\",\"interpretation\":\"a collision disproves losslessness independently of decoder rounding\"}}",profile.id());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockcap::displaylink::{
        video::{encode_frame, BgraSurface, DamageEncoder, Error, FrameEncoder, FrameKind},
        wire::Envelope,
    };

    #[test]
    fn oversized_input_survives_frame_packing_cache_and_damage_replay() {
        let fixture = image_fixtures()
            .into_iter()
            .find(|f| f.name == "saturated_noise_649")
            .unwrap();
        let profile = RidgeProfile::ChromaDetail;
        let strip = encode_strip(profile, 0, 0, &fixture.pixels).unwrap();
        assert_eq!(strip.original_bytes(), 4094);
        assert_eq!(strip.as_bytes().len(), 4062);
        for rounding in [Rounding::Nearest, Rounding::Floor] {
            let decoded = decode_strip(profile, strip.as_bytes(), rounding).unwrap();
            let metrics = image_metrics(&fixture.pixels, &decoded.pixels);
            assert!(metrics.maximum_channel_error <= 2);
        }
        let surface = BgraSurface::new(64, 16, 256, fixture.pixels.as_flattened()).unwrap();
        let kind = FrameKind::Running;
        let full = encode_frame(profile, &surface, 0, 1, kind, 8192).unwrap();
        let (record, rest) = Envelope::split(&full).unwrap();
        assert_eq!(full.len() - rest.len(), 4080);
        assert_eq!(rest.len(), 96);
        assert_eq!(record.auxiliary(), 0);
        assert_eq!(&record.body()[2..], strip.as_bytes());
        assert!(matches!(
            encode_frame(profile, &surface, 0, 1, kind, full.len() - 1),
            Err(Error::Budget(_))
        ));
        let mut cached = FrameEncoder::new(profile, 65536);
        for _ in 0..2 {
            assert_eq!(cached.encode(&surface, 0, 1, kind, 8192).unwrap(), full);
        }
        let mut damage = DamageEncoder::new(profile, 65536);
        // Only subsequent changes incur replay debt, never the initial full frame.
        let blank = BgraSurface::new(64, 16, 256, &[0; 4096]).unwrap();
        let initial = damage
            .prepare(&blank, 0, 0, kind, false, 8192)
            .unwrap()
            .unwrap();
        damage.acknowledge(initial).unwrap();
        assert!(!damage.has_replay());
        let first = damage
            .prepare(&surface, 0, 1, kind, false, 8192)
            .unwrap()
            .unwrap();
        assert_eq!(first.bytes(), full);
        damage.acknowledge(first).unwrap();
        let replay = damage.prepare_replay(0, 2, 8192).unwrap().unwrap();
        assert_eq!(&replay.bytes()[..4080], &full[..4080]);
        damage.acknowledge(replay).unwrap();
    }
}
