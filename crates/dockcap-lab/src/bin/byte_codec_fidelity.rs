//! Offline byte-command diagnostic. No RGB interpretation, capture or USB calls.
use dockcap_codec::raw_bytes::{decode_contiguous, encode, encode_adaptive, encode_rle};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("scope=synthetic_bytes hardware_compatibility=unverified");
    for (name, input) in [
        ("flat", vec![0x7f; 4096]),
        ("alternating", (0..4096).map(|i| (i & 1) as u8).collect()),
        (
            "mixed",
            (0..4096)
                .map(|i| {
                    if i / 256 % 2 == 0 {
                        0x7f
                    } else {
                        (i & 1) as u8
                    }
                })
                .collect(),
        ),
    ] {
        let raw = encode(0x1000, &input)?;
        let rle = encode_rle(0x1000, &input)?;
        let adaptive = encode_adaptive(0x1000, &input)?;
        for encoded in [&raw, &rle, &adaptive] {
            let decoded = decode_contiguous(encoded, input.len())?;
            assert_eq!(decoded.address, Some(0x1000));
            assert_eq!(decoded.bytes, input);
        }
        assert!(adaptive.len() <= raw.len());
        println!(
            "fixture={name} input={} raw={} rle={} adaptive={} byte_exact=true",
            input.len(),
            raw.len(),
            rle.len(),
            adaptive.len()
        );
    }
    Ok(())
}
