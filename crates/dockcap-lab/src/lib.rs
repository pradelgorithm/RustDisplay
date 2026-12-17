//! Deterministic inputs and measurement semantics owned by offline laboratory tools.
//! Read-only process benchmarks live in a separate module; codecs never open USB.
pub mod performance;
fn random_byte(state: &mut u32) -> u8 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state as u8
}

pub struct ImageFixture {
    pub name: &'static str,
    pub pixels: [[u8; 4]; 1024],
}

/// Identical already-generated pixels are reused across profiles and rounding models.
pub fn image_fixtures() -> Vec<ImageFixture> {
    let black = [[0, 0, 0, 255]; 1024];
    let mut one_blue_code = black;
    one_blue_code[2][0] = 1;
    let mut random = 0x12345678u32;
    let noise: [[u8; 4]; 1024] = std::array::from_fn(|_| {
        [
            random_byte(&mut random),
            random_byte(&mut random),
            random_byte(&mut random),
            255,
        ]
    });
    // Strip 649 (zero based) of the seed 0x12345678 saturated stream.
    // Chroma Detail needs 4094 bytes before bounded AC reduction.
    let mut seed = 0x71f5_b334u32;
    let saturated = std::array::from_fn(|_| {
        let [b, g, r] = std::array::from_fn(|_| (random_byte(&mut seed) & 1) * 255);
        [b, g, r, 255]
    });
    let edges = std::array::from_fn(|index| match (index % 64 + index / 64) % 4 {
        0 => [3, 17, 251, 255],
        1 => [247, 4, 29, 255],
        2 => [11, 239, 5, 255],
        _ => [241, 243, 247, 255],
    });
    let texture = std::array::from_fn(|index| {
        let x = (index % 64) as f64;
        let y = (index / 64) as f64;
        std::array::from_fn(|channel| {
            if channel == 3 {
                return 255;
            }
            let low = 110.0
                + 70.0 * (x * 0.12 + channel as f64).sin()
                + 35.0 * (y * 0.25 + channel as f64 * 0.3).cos();
            (low + f64::from(noise[index][channel] % 17) - 8.0)
                .round()
                .clamp(0.0, 255.0) as u8
        })
    });
    [
        ("flat_black", black),
        ("flat_white", [[255, 255, 255, 255]; 1024]),
        ("flat_gray_127", [[127, 127, 127, 255]; 1024]),
        ("flat_red", [[0, 0, 255, 255]; 1024]),
        ("flat_green", [[0, 255, 0, 255]; 1024]),
        ("flat_blue", [[255, 0, 0, 255]; 1024]),
        ("one_blue_code", one_blue_code),
        ("fine_color_edges", edges),
        ("photo_like_synthetic_texture", texture),
        ("deterministic_noise", noise),
        ("saturated_noise_649", saturated),
    ]
    .into_iter()
    .map(|(name, pixels)| ImageFixture { name, pixels })
    .collect()
}

#[derive(Debug, PartialEq)]
pub struct ErrorMetrics {
    pub pixel_mismatches: usize,
    pub channel_mismatches: usize,
    pub mean_absolute_channel_error: f64,
    pub maximum_channel_error: u8,
}

pub fn image_metrics(input: &[[u8; 4]; 1024], output: &[[u8; 4]; 1024]) -> ErrorMetrics {
    let mut metrics = ErrorMetrics {
        pixel_mismatches: 0,
        channel_mismatches: 0,
        mean_absolute_channel_error: 0.0,
        maximum_channel_error: 0,
    };
    let mut absolute = 0u64;
    for (original, decoded) in input.iter().zip(output) {
        metrics.pixel_mismatches += usize::from(original[..3] != decoded[..3]);
        for (&a, &b) in original[..3].iter().zip(&decoded[..3]) {
            let error = a.abs_diff(b);
            metrics.channel_mismatches += usize::from(error != 0);
            absolute += u64::from(error);
            metrics.maximum_channel_error = metrics.maximum_channel_error.max(error);
        }
    }
    metrics.mean_absolute_channel_error = absolute as f64 / 3072.0;
    metrics
}

#[derive(Clone, Copy)]
pub enum FramePattern {
    Black,
    Desktop,
    Gradient,
    Noise,
}
impl FramePattern {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "black" => Ok(Self::Black),
            "desktop" => Ok(Self::Desktop),
            "gradient" => Ok(Self::Gradient),
            "noise" => Ok(Self::Noise),
            _ => Err("pattern must be black, desktop, gradient or noise"),
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Self::Black => "black",
            Self::Desktop => "desktop",
            Self::Gradient => "gradient",
            Self::Noise => "noise",
        }
    }
}

/// Preserves the former encode_bench source-generation semantics and seed.
pub fn frame_fixture(
    width: u16,
    height: u16,
    pattern: FramePattern,
    maximum_bytes: usize,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if width == 0 || height == 0 {
        return Err("fixture dimensions must be nonzero".into());
    }
    let length = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n <= maximum_bytes)
        .ok_or("frame fixture exceeds caller allocation budget")?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length)?;
    bytes.resize(length, 0);
    let mut random = 0x12345678u32;
    for (index, pixel) in bytes.chunks_exact_mut(4).enumerate() {
        let (x, y) = (index % usize::from(width), index / usize::from(width));
        let rgb = match pattern {
            FramePattern::Black => [0; 3],
            FramePattern::Gradient => {
                let horizontal = x * 255 / usize::from(width);
                let vertical = y * 255 / usize::from(height);
                [
                    horizontal as u8,
                    vertical as u8,
                    ((horizontal + vertical) / 2) as u8,
                ]
            }
            FramePattern::Desktop => {
                if y % 128 < 24 {
                    [48, 48, 48]
                } else if x % 320 < 4 || y % 128 < 28 {
                    [210, 210, 210]
                } else if x % 320 > 24
                    && x % 320 < 240
                    && y % 128 > 40
                    && y % 128 < 96
                    && (x + y) % 12 < 3
                {
                    [32, 48, 64]
                } else {
                    [(x % 256) as u8, (y % 256) as u8, 224]
                }
            }
            FramePattern::Noise => std::array::from_fn(|_| random_byte(&mut random)),
        };
        pixel.copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
    }
    Ok(bytes)
}

/// Escape diagnostic errors without introducing a JSON-only dependency.
pub fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            c if c < '\u{20}' => output.push_str(&format!("\\u{:04x}", c as u32)),
            c => output.push(c),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_metrics_ignore_alpha_and_count_rgb_error() {
        let original = [[0, 0, 0, 0]; 1024];
        let mut changed = original;
        changed[0] = [3, 0, 0, 255];
        changed[1][3] = 255;
        let metrics = image_metrics(&original, &changed);
        assert_eq!(metrics.pixel_mismatches, 1);
        assert_eq!(metrics.channel_mismatches, 1);
        assert_eq!(metrics.maximum_channel_error, 3);
        assert_eq!(metrics.mean_absolute_channel_error, 3.0 / 3072.0);
    }
    #[test]
    fn fixtures_are_deterministic_and_frame_budget_is_enforced() {
        let first = image_fixtures();
        let second = image_fixtures();
        assert_eq!(first.len(), 11);
        for (a, b) in first.iter().zip(second) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.pixels, b.pixels);
        }
        assert!(frame_fixture(0, 16, FramePattern::Black, 4096).is_err());
        assert!(frame_fixture(64, 16, FramePattern::Black, 4095).is_err());
        assert_eq!(
            frame_fixture(64, 16, FramePattern::Black, 4096)
                .unwrap()
                .len(),
            4096
        );
        assert_eq!(json_string("\"\\\n\0"), "\"\\\"\\\\\\n\\u0000\"");
    }
}
