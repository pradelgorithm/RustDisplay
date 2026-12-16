//! Offline property fuzzing. Every failing sample can be replayed by seed.
use dockcap_codec::{
    haar::{
        self,
        diagnostic::{decode_strip, Rounding},
        Strip,
    },
    raw_bytes, RidgeProfile,
};

fn check(seed: u64) {
    let mut state = seed;
    let mut random = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as u32
    };
    let x = random() as u16 & !63;
    let y = random() as u16 & !15;
    let solid = random().to_le_bytes();
    let mut pixels = std::array::from_fn(|i| {
        let p = random().to_le_bytes();
        match seed % 5 {
            0 => solid,
            1 => p.map(|v| if v < 128 { 0 } else { 255 }),
            2 if i % 64 != 63 => solid,
            3 => [if i % 2 == 0 { 0 } else { 255 }; 4],
            _ => p,
        }
    });
    let mut previous = None;
    for profile in RidgeProfile::ALL {
        let fresh = haar::encode_strip(profile, x, y, &pixels).unwrap();
        assert!(fresh.as_bytes().len() <= Strip::MAX_BYTES);
        assert_eq!((fresh.x(), fresh.y()), (x, y));
        decode_strip(profile, fresh.as_bytes(), Rounding::Nearest).unwrap();
        // Both profiles ignore alpha. Reusing a different profile's allocation
        // must have exactly the same result as a fresh encoding.
        for px in &mut pixels {
            px[3] ^= 255;
        }
        let reused = haar::encode_strip_reusing(profile, x, y, &pixels, previous).unwrap();
        assert_eq!(fresh.as_bytes(), reused.as_bytes(), "seed {seed}");
        previous = Some(reused);
    }
    let len = [1, 255, 256, 257, 1024][seed as usize % 5];
    let input = &pixels.as_flattened()[..len];
    let encoded = raw_bytes::encode_adaptive(0, input).unwrap();
    let decoded = raw_bytes::decode_contiguous(&encoded, len).unwrap();
    assert_eq!(decoded.bytes, input);
    assert!(raw_bytes::decode_contiguous(&encoded, len - 1).is_err());
}

#[test]
fn encoder_properties() {
    for seed in 0..5 {
        check(seed);
    }
}

#[test]
#[ignore = "long randomized run in the CI fuzz job"]
fn fuzz_encoder() {
    let start = std::env::var("FUZZ_SEED")
        .unwrap_or_else(|_| "0".into())
        .parse::<u64>()
        .unwrap();
    for i in 0..10_000 {
        let seed = start.wrapping_add(i);
        if let Err(error) = std::panic::catch_unwind(|| check(seed)) {
            eprintln!("Replay with FUZZ_SEED={seed}");
            std::panic::resume_unwind(error);
        }
    }
}
