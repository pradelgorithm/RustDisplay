//! A profile binds encoder quantizers to the exact decoder configuration.
//! Custom tables have offline validation; device acceptance requires live proof.
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RidgeProfile {
    /// Existing profile with user-confirmed clean desktop output.
    #[default]
    Balanced,
    /// Gentler chroma quantization, still lossy. Experimental hardware acceptance.
    ChromaDetail,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("unknown Ridge profile {0:?}; expected balanced or chroma-detail")]
pub struct ParseProfileError(String);

impl FromStr for RidgeProfile {
    type Err = ParseProfileError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "balanced" => Ok(Self::Balanced),
            "chroma-detail" => Ok(Self::ChromaDetail),
            _ => Err(ParseProfileError(value.into())),
        }
    }
}
impl fmt::Display for RidgeProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}
impl RidgeProfile {
    pub const ALL: [Self; 2] = [Self::Balanced, Self::ChromaDetail];
    pub const fn id(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::ChromaDetail => "chroma-detail",
        }
    }
    pub const fn is_experimental(self) -> bool {
        matches!(self, Self::ChromaDetail)
    }
    pub const fn decoder_words(self) -> &'static [u16; 42] {
        match self {
            Self::Balanced => &BALANCED_WORDS,
            Self::ChromaDetail => &CHROMA_DETAIL_WORDS,
        }
    }
    pub(crate) const fn quantization_step(self, luma: bool, index: usize) -> i32 {
        step(self.decoder_words(), luma, index)
    }
    pub(crate) fn quantizers(self, luma: bool) -> &'static [Quantizer; 64] {
        match (self, luma) {
            (Self::Balanced, true) => &BALANCED_LUMA,
            (Self::Balanced, false) => &BALANCED_CHROMA,
            (Self::ChromaDetail, true) => &DETAIL_LUMA,
            (Self::ChromaDetail, false) => &DETAIL_CHROMA,
        }
    }
}

const CHROMA_DETAIL_WORDS: [u16; 42] = [
    82, 10, 1, 1, 0, 32, 32, 16, 16, 16, 16, 16, 16, 16, 16, 16, 32, 1, 1, 1, 8, 8, 4, 8, 8, 4, 16,
    16, 8, 1, 1, 1, 16, 16, 2, 16, 16, 2, 32, 32, 4, 0,
];
const DETAIL_LUMA: [Quantizer; 64] = quantizers(&CHROMA_DETAIL_WORDS, true);
const DETAIL_CHROMA: [Quantizer; 64] = quantizers(&CHROMA_DETAIL_WORDS, false);

// Published Ridge configuration protocol data. This is the single owner of
// both emitted decoder steps and encoder quantization divisors. The inter-level
// unit triplets and framing words are preserved byte-for-byte.
const BALANCED_WORDS: [u16; 42] = [
    82, 10, 1, 1, 0, 64, 64, 16, 16, 16, 16, 16, 16, 16, 32, 32, 32, 1, 1, 1, 16, 16, 4, 16, 16, 4,
    32, 32, 8, 1, 1, 1, 32, 32, 2, 32, 32, 2, 64, 64, 4, 0,
];

const fn step(words: &[u16; 42], luma: bool, index: usize) -> i32 {
    let triplet = match index {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4..=7 => 5,
        8..=11 => 6,
        12..=15 => 7,
        16..=31 => 9,
        32..=47 => 10,
        _ => 11,
    };
    words[5 + triplet * 3 + if luma { 2 } else { 0 }] as i32
}

#[derive(Clone, Copy)]
pub(crate) struct Quantizer {
    shift: u32,
    bias: i32,
    negative_correction: i32,
}

impl Quantizer {
    #[inline]
    pub(crate) const fn apply(self, value: i32) -> i32 {
        (value + self.bias + ((value >> 31) & self.negative_correction)) >> self.shift
    }

    #[inline]
    pub(crate) fn apply_lanes(self, value: wide::i16x8) -> wide::i16x8 {
        use wide::i16x8;
        (value
            + i16x8::splat(self.bias as i16)
            + ((value >> 15) & i16x8::splat(self.negative_correction as i16)))
            >> self.shift
    }
}

const fn quantizers(words: &[u16; 42], luma: bool) -> [Quantizer; 64] {
    let mut result = [Quantizer {
        shift: 0,
        bias: 0,
        negative_correction: 0,
    }; 64];
    let mut index = 0;
    while index < 64 {
        let step = step(words, luma, index) as u32;
        assert!(step.is_power_of_two());
        let truncate = luma && index >= 16 && index <= 47;
        let bias = if truncate { 0 } else { step as i32 / 2 };
        let negative_correction = if truncate { step as i32 - 1 } else { 0 };
        // Raw 8-bit colour/Haar coefficients are bounded by 64*255. The
        // vectorized path must also hold the complete rounding intermediate.
        assert!(16_320 + bias + negative_correction <= i16::MAX as i32);
        result[index] = Quantizer {
            shift: step.trailing_zeros(),
            bias,
            negative_correction,
        };
        // Each AC band subtracts equal halves of an area of 64, 16 or
        // 4 pixels. Bound both endpoints at compile time so the hot path
        // never needs a per-lane clamp. Chroma differences span -255..255.
        if index > 0 {
            let area = match index {
                1..=3 => 64,
                4..=15 => 16,
                _ => 4,
            };
            let bound = area / 2 * if luma { 255 } else { 510 };
            let max = if luma { 511 } else { 1023 };
            assert!(result[index].apply(-bound) >= -max && result[index].apply(bound) <= max);
        }
        if index >= 16 {
            let first = result[index / 8 * 8];
            assert!(
                first.shift == result[index].shift
                    && first.bias == bias
                    && first.negative_correction == negative_correction
            );
        }
        index += 1;
    }
    result
}

// Derived entirely at compile time from the advertised decoder words. No
// runtime divide/ilog2 is needed for the signed power-of-two quantizers.
const BALANCED_LUMA: [Quantizer; 64] = quantizers(&BALANCED_WORDS, true);
const BALANCED_CHROMA: [Quantizer; 64] = quantizers(&BALANCED_WORDS, false);
