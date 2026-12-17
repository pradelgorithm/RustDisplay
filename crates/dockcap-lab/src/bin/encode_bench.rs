//! Offline complete-frame benchmark. Never opens a USB device or a display.
use dockcap::displaylink::video::{
    encode_frame, BgraSurface, DamageEncoder, FrameEncoder, FrameKind,
};
use dockcap::{DirtyRegion, FrameMeta, PixelFormat, Rect};
use dockcap_codec::RidgeProfile;
use dockcap_lab::{frame_fixture, FramePattern};
use std::{hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let profile = if args.first().is_some_and(|arg| arg == "--profile") {
        let value = args.get(1).ok_or("missing --profile value")?;
        let profile = value.parse::<RidgeProfile>()?;
        args.drain(..2);
        profile
    } else {
        RidgeProfile::Balanced
    };
    if !(4..=5).contains(&args.len())
        || args.get(4).is_some_and(|s| {
            !matches!(
                s.as_str(),
                "cached-static"
                    | "cached-moving"
                    | "uncached-moving"
                    | "damage-moving"
                    | "damage-hinted-moving"
                    | "damage-hinted-full-motion"
                    | "cached-full-motion"
                    | "damage-full-motion"
                    | "uncached-full-motion"
            )
        })
    {
        return Err("usage: encode_bench [--profile balanced|chroma-detail] WIDTH HEIGHT black|desktop|gradient|noise WARM_SAMPLES [cached-static|cached-moving|uncached-moving|damage-moving|damage-hinted-moving|damage-hinted-full-motion|cached-full-motion|damage-full-motion|uncached-full-motion]".into());
    }
    let width = args[0].parse::<u16>()?;
    let height = args[1].parse::<u16>()?;
    let count = args[3].parse::<std::num::NonZeroU16>()?.get();
    let pattern = FramePattern::parse(&args[2])?;
    let mut source = frame_fixture(width, height, pattern, 128 * 1024 * 1024)?;
    let mut cache = FrameEncoder::new(profile, 64 * 1024 * 1024);
    let mut damage = DamageEncoder::new(profile, 64 * 1024 * 1024);
    let mut samples = Vec::with_capacity(usize::from(count) + 1);
    let mut bytes = 0;
    let mut wire_bytes = 0;
    for frame in 0..=u32::from(count) {
        // Change a moving64-pixel-wide stripe on each sample. Unlike the static
        // case this exercises cache invalidation and partial reuse together.
        if args.get(4).is_some_and(|s| s.ends_with("-moving")) {
            let x = (frame as usize * 64) % usize::from(width);
            for row in source.chunks_exact_mut(usize::from(width) * 4) {
                for pixel in row[x * 4..(x + 64).min(usize::from(width)) * 4].chunks_exact_mut(4) {
                    pixel[0] ^= 127;
                }
            }
        }
        if args.get(4).is_some_and(|s| s.ends_with("-full-motion")) {
            for pixel in source.chunks_exact_mut(4) {
                pixel[0] = pixel[0].wrapping_add(17);
                pixel[1] = pixel[1].wrapping_add(7);
                pixel[2] = pixel[2].wrapping_add(11);
            }
        }
        let start = Instant::now();
        let meta;
        let surface = if args.get(4).is_some_and(|s| s.starts_with("damage-hinted-")) {
            let bounds = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
            let stripe = (frame as usize * 64) % usize::from(width);
            let dirty = if args[4].ends_with("-moving") {
                let rect = Rect::new(
                    stripe as f64,
                    0.0,
                    (usize::from(width) - stripe).min(64) as f64,
                    f64::from(height),
                );
                DirtyRegion::from_rects([rect], bounds, 16)
            } else {
                DirtyRegion::full(bounds)
            };
            meta = FrameMeta {
                display_id: 1,
                sequence: u64::from(frame),
                width: usize::from(width),
                height: usize::from(height),
                bytes_per_row: usize::from(width) * 4,
                format: PixelFormat::Bgra8,
                presentation_time: Some(std::time::Duration::from_nanos(
                    u64::from(frame) * 16_666_667,
                )),
                dirty,
            };
            BgraSurface::from_capture(&meta, &source)?
        } else {
            BgraSurface::new(width, height, usize::from(width) * 4, &source)?
        };
        if args.get(4).is_some_and(|s| s.starts_with("damage-")) {
            let update = damage
                .prepare(
                    &surface,
                    0,
                    frame,
                    FrameKind::Running,
                    false,
                    64 * 1024 * 1024,
                )?
                .ok_or("moving benchmark unexpectedly produced no update")?;
            bytes = update.bytes().len();
            wire_bytes = bytes * if update.is_keyframe() { 2 } else { 1 };
            black_box(update.bytes());
            damage.acknowledge(update)?;
        } else {
            let encoded = if args.get(4).is_some_and(|s| s.starts_with("cached-")) {
                cache.encode(&surface, 0, frame, FrameKind::Running, 64 * 1024 * 1024)?
            } else {
                encode_frame(
                    profile,
                    black_box(&surface),
                    0,
                    frame,
                    FrameKind::Running,
                    64 * 1024 * 1024,
                )?
            };
            bytes = encoded.len();
            wire_bytes = bytes * 2;
            black_box(&encoded);
        }
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let first = samples.remove(0);
    samples.sort_by(f64::total_cmp);
    let median = samples[samples.len() / 2];
    let p95 = samples[(samples.len() * 95).div_ceil(100).saturating_sub(1)];
    let p99 = samples[(samples.len() * 99).div_ceil(100).saturating_sub(1)];
    let packing = dockcap_codec::haar::PACKING_NAME;
    println!("{{\"packing\":\"{packing}\",\"profile\":\"{}\",\"experimental\":{},\"width\":{width},\"height\":{height},\"pattern\":\"{}\",\"cache\":\"{}\",\"warm_samples\":{count},\"encoded_bytes\":{bytes},\"wire_bytes_last_sample\":{wire_bytes},\"first_ms\":{first:.3},\"warm_median_ms\":{median:.3},\"warm_p95_ms\":{p95:.3},\"warm_p99_ms\":{p99:.3},\"scope\":\"CPU preparation only, excludes USB\"}}",profile.id(), profile.is_experimental(), pattern.id(),args.get(4).map(String::as_str).unwrap_or("disabled"));
    Ok(())
}
