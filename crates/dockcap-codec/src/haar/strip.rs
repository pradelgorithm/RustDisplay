//! Ridge/Wide grammar: significance, differential DC, then two AC row streams.

#[cfg(test)]
use super::analyze_bgra_block;
use super::RidgeProfile;
mod batch;

/// Build-selected AC packer. Both implementations use the same wire grammar.
pub const PACKING_NAME: &str = if cfg!(feature = "experimental-prefix-packing") {
    "experimental-prefix4"
} else {
    "triple"
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("Ridge strips must start on a 64 by 16 pixel boundary")]
    Coordinates,
    #[error("encoded strip needs {0} bytes; the record permits at most 4062")]
    Size(usize),
}

/// Complete encoded strip, without the record's two-byte length prefix.
/// Construction owns validation; callers cannot create a malformed strip.
#[derive(Clone, Debug)]
pub struct Strip {
    x: u16,
    y: u16,
    bytes: Vec<u8>,
}

impl Strip {
    pub const MAX_BYTES: usize = 4062;
    pub fn x(&self) -> u16 {
        self.x
    }
    pub fn y(&self) -> u16 {
        self.y
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

// The wire packs successive bits into a byte from bit 0 upwards. Multi-bit
// payload fields have their own order: Wide emits their most significant bit
// first. Keep that distinction at the bit writer's boundary.
struct BitStream<const CAPACITY: usize> {
    bytes: [u8; CAPACITY],
    length: usize,
    pending: u64,
    used: u32,
}

impl<const CAPACITY: usize> Default for BitStream<CAPACITY> {
    fn default() -> Self {
        Self {
            bytes: [0; CAPACITY],
            length: 0,
            pending: 0,
            used: 0,
        }
    }
}

impl<const CAPACITY: usize> BitStream<CAPACITY> {
    #[inline]
    fn append(&mut self, bytes: &[u8]) {
        let end = self.length.saturating_add(bytes.len());
        if let Some(target) = self.bytes.get_mut(self.length..end) {
            target.copy_from_slice(bytes);
        }
        // Keep the required size even on overflow, so finish returns a tagged
        // size error rather than exposing truncated bytes or indexing past storage.
        self.length = end;
    }

    #[inline]
    fn word(&mut self, value: u64, count: u32) {
        debug_assert!(count <= 60);
        debug_assert!(value >> count == 0);
        let remaining = 64 - self.used;
        self.pending |= value << self.used;
        if count >= remaining {
            self.append(&self.pending.to_le_bytes());
            // Three AC tokens occupy at most 60 bits, so remaining is at most 60
            // here. No shift by 64 or second output-word flush is possible.
            self.pending = value >> remaining;
            self.used = count - remaining;
        } else {
            self.used += count;
        }
    }

    #[inline]
    fn bit(&mut self, value: bool) {
        self.word(u64::from(value), 1);
    }

    #[inline]
    fn field(&mut self, count: u32, terminated: bool, value: u32) {
        let prefix = count + u32::from(terminated);
        let payload = if count == 0 {
            0
        } else {
            value.reverse_bits() >> (32 - count)
        };
        self.word(
            u64::from(((1 << count) - 1) | (payload << prefix)),
            prefix + count,
        );
    }

    fn finish(&mut self) -> Result<&[u8], Error> {
        self.append(&self.pending.to_le_bytes()[..self.used.div_ceil(8) as usize]);
        self.pending = 0;
        self.used = 0;
        self.bytes
            .get(..self.length)
            .ok_or(Error::Size(self.length))
    }

    #[inline]
    fn value(&mut self, coefficient: i32, maximum: u32) {
        let token = coefficient_token(coefficient, maximum);
        self.word(u64::from(token.bits), token.count);
    }

    fn values<const MAXIMUM: u32>(&mut self, coefficients: &[i16]) {
        #[cfg(feature = "experimental-prefix-packing")]
        self.values_prefix::<MAXIMUM>(coefficients);
        #[cfg(not(feature = "experimental-prefix-packing"))]
        self.values_triples::<MAXIMUM>(coefficients);
    }

    #[cfg(any(test, not(feature = "experimental-prefix-packing")))]
    fn values_triples<const MAXIMUM: u32>(&mut self, coefficients: &[i16]) {
        // Assemble three independent tokens before updating the serial bit
        // accumulator. The wire sequence is identical; no field grows wider.
        let mut triples = coefficients.chunks_exact(3);
        for triple in &mut triples {
            let first = coefficient_token(i32::from(triple[0]), MAXIMUM);
            let second = coefficient_token(i32::from(triple[1]), MAXIMUM);
            let third = coefficient_token(i32::from(triple[2]), MAXIMUM);
            self.word(
                u64::from(first.bits)
                    | (u64::from(second.bits) << first.count)
                    | (u64::from(third.bits) << (first.count + second.count)),
                first.count + second.count + third.count,
            );
        }
        for &last in triples.remainder() {
            self.value(i32::from(last), MAXIMUM);
        }
    }

    #[cfg(any(test, feature = "experimental-prefix-packing"))]
    fn values_prefix<const MAXIMUM: u32>(&mut self, coefficients: &[i16]) {
        const { assert!(MAXIMUM == 9 || MAXIMUM == 10) };
        // Four tokens occupy at most 80 bits. Prefix offsets separate their
        // packing from the accumulator. u128 owns both complete output words;
        // no indexed scatter, heap allocation or shared writes are required.
        let mut batches = coefficients.chunks_exact(4);
        for batch in &mut batches {
            let [a, b, c, d]: [Codeword; 4] =
                std::array::from_fn(|i| coefficient_token(i32::from(batch[i]), MAXIMUM));
            let ab = a.count + b.count;
            let abc = ab + c.count;
            let packed = u128::from(a.bits)
                | (u128::from(b.bits) << a.count)
                | (u128::from(c.bits) << ab)
                | (u128::from(d.bits) << abc);
            let end = self.used + ab + c.count + d.count;
            let low = self.pending | ((packed as u64) << self.used);
            if end < 64 {
                self.pending = low;
            } else {
                self.append(&low.to_le_bytes());
                let high = (packed >> (64 - self.used)) as u64;
                if end < 128 {
                    self.pending = high;
                } else {
                    self.append(&high.to_le_bytes());
                    // end >= 128 implies used >= 48; this cannot shift by 128.
                    self.pending = (packed >> (128 - self.used)) as u64;
                }
            }
            self.used = end % 64;
        }
        for &last in batches.remainder() {
            self.value(i32::from(last), MAXIMUM);
        }
    }

    fn chroma_extent(&mut self, last: usize) {
        if last == 0 {
            self.bit(false);
            return;
        }
        let category = (last + 1).ilog2();
        self.field(category, true, (last + 1 - (1 << category)) as u32);
    }

    fn luma_extent(&mut self, last: usize) {
        let category = (64 - last).ilog2();
        let residual = if last == 0 {
            0
        } else {
            64 - (1 << category) - last
        };
        self.field(category, true, residual as u32);
    }
}

#[derive(Clone, Copy)]
struct Codeword {
    bits: u32,
    count: u32,
}

#[inline]
fn coefficient_token(coefficient: i32, maximum: u32) -> Codeword {
    // Clamp before indexing to preserve the established escape saturation.
    match maximum {
        10 => COEFFICIENT_CODES_10[(coefficient.clamp(-1023, 1023) + 1023) as usize],
        9 => COEFFICIENT_CODES_9[(coefficient.clamp(-511, 511) + 511) as usize],
        _ => coefficient_code(coefficient, maximum),
    }
}

// The wire grammar is invariant for the two coefficient ceilings. Generate
// its complete signed codebooks at compile time instead of recomputing bit
// categories and reversing payload bits for every coefficient of every frame.
const fn coefficient_code(coefficient: i32, maximum: u32) -> Codeword {
    if coefficient == 0 {
        return Codeword { bits: 0, count: 1 };
    }
    let ceiling = (1 << maximum) - 1;
    let magnitude = coefficient.unsigned_abs();
    let magnitude = if magnitude < ceiling {
        magnitude
    } else {
        ceiling
    };
    let category = 32 - magnitude.leading_zeros();
    let residual = magnitude - (1 << (category - 1));
    let value = (residual << 1) | (coefficient > 0) as u32;
    let prefix = category + (category < maximum) as u32;
    Codeword {
        bits: ((1 << category) - 1) | ((value.reverse_bits() >> (32 - category)) << prefix),
        count: prefix + category,
    }
}

const fn codebook<const N: usize>(maximum: u32) -> [Codeword; N] {
    assert!(N == (1 << (maximum + 1)) - 1);
    let mut codes = [Codeword { bits: 0, count: 0 }; N];
    let mut index = 0;
    while index < N {
        codes[index] = coefficient_code(index as i32 - (N / 2) as i32, maximum);
        index += 1;
    }
    codes
}

static COEFFICIENT_CODES_10: [Codeword; 2047] = codebook(10);
static COEFFICIENT_CODES_9: [Codeword; 1023] = codebook(9);

struct Plane {
    values: [i16; 64],
    last: usize,
}

#[cfg(test)]
fn quantize(profile: RidgeProfile, raw: [i32; 64], luma: bool) -> Plane {
    let mut last = 0;
    let quantizers = profile.quantizers(luma);
    let values = std::array::from_fn(|index| {
        let value = raw[index];
        let rounded = quantizers[index].apply(value);
        let rounded = if luma && index != 0 {
            rounded.clamp(-2048, 2047)
        } else {
            rounded
        };
        if index != 0 && rounded != 0 {
            last = index;
        }
        i16::try_from(rounded).expect("8-bit colour transform coefficient fits i16")
    });
    Plane { values, last }
}

/// Encode a row-major 64×16 BGRA rectangle. All sixteen 8×8 blocks share
/// differential-DC predictors; AC coding starts afresh at the second block row.
/// No hardware I/O, global state, unsafe code or external encoder is used.
pub fn encode_strip(
    profile: RidgeProfile,
    x: u16,
    y: u16,
    pixels: &[[u8; 4]; 1024],
) -> Result<Strip, Error> {
    if x % 64 != 0 || y % 16 != 0 {
        return Err(Error::Coordinates);
    }
    let blocks = batch::quantized_blocks(profile, pixels);
    encode_blocks(x, y, &blocks)
}

#[cfg(test)]
fn scalar_blocks(profile: RidgeProfile, pixels: &[[u8; 4]; 1024]) -> [[Plane; 3]; 16] {
    std::array::from_fn(|block| {
        let left = block % 8 * 8;
        let top = block / 8 * 8;
        let samples = std::array::from_fn(|p| pixels[(top + p / 8) * 64 + left + p % 8]);
        let coefficients = analyze_bgra_block(&samples);
        [
            quantize(profile, coefficients.cr, false),
            quantize(profile, coefficients.cb, false),
            quantize(profile, coefficients.y, true),
        ]
    })
}

fn encode_blocks(x: u16, y: u16, blocks: &[[Plane; 3]; 16]) -> Result<Strip, Error> {
    let mut main = BitStream::<256>::default();
    for [cr, cb, y] in blocks {
        main.chroma_extent(cr.last);
        main.chroma_extent(cb.last);
        main.luma_extent(y.last);
    }
    let mut previous = [0; 3];
    for block in blocks {
        for (plane, prediction) in block.iter().zip(&mut previous) {
            let dc = i32::from(plane.values[0]);
            main.value(dc - *prediction, 10);
            *prediction = dc;
        }
    }
    // Main stream: at most16*(3*13 extent bits +3*20 DC bits) =198bytes.
    // Each AC row: at most8*63*(20+20+18) bits =3654bytes.
    // These format-derived capacities replace three growing heap allocations.
    // Filled in place: returning each 4 KiB stream from a closure would move it.
    let mut rows = [BitStream::<4096>::default(), BitStream::<4096>::default()];
    for (ac, row) in rows.iter_mut().zip(blocks.chunks_exact(8)) {
        for [cr, cb, y] in row {
            ac.values::<10>(&cr.values[1..=cr.last]);
            ac.values::<10>(&cb.values[1..=cb.last]);
            ac.values::<9>(&y.values[1..=y.last]);
        }
    }
    let [first_row, second_row] = &mut rows;
    let rows = [first_row.finish()?, second_row.finish()?];
    let main = main.finish()?;
    let even = |length: usize| (length + 1) & !1;
    let first = 18 + even(main.len());
    let second = first + even(rows[0].len());
    let length = second + even(rows[1].len());
    if length > Strip::MAX_BYTES {
        return Err(Error::Size(length));
    }
    let mut bytes = vec![0; length];
    bytes[..2].copy_from_slice(&[1, 0x28]);
    bytes[2..4].copy_from_slice(&x.to_le_bytes());
    bytes[4..6].copy_from_slice(&y.to_le_bytes());
    bytes[10..12].copy_from_slice(&(first as u16).to_le_bytes());
    bytes[12..14].copy_from_slice(&(second as u16).to_le_bytes());
    bytes[16..16 + main.len()].copy_from_slice(main);
    bytes[first..first + rows[0].len()].copy_from_slice(rows[0]);
    bytes[second..second + rows[1].len()].copy_from_slice(rows[1]);
    Ok(Strip { x, y, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_batches_match_scalar_at_every_pending_alignment_and_ac_length() {
        let mut random = 0x9173_259bu32;
        for maximum in [9, 10] {
            for alignment in 0..64 {
                for length in 0..=63 {
                    for pattern in 0..4 {
                        let coefficients: [i16; 63] = std::array::from_fn(|i| {
                            random ^= random << 13;
                            random ^= random >> 17;
                            random ^= random << 5;
                            match pattern {
                                0 => 0,
                                1 => {
                                    if i % 2 == 0 {
                                        i16::MIN
                                    } else {
                                        i16::MAX
                                    }
                                }
                                2 => random as i16,
                                _ => (random as i16) >> (i % 16),
                            }
                        });
                        let mut actual = BitStream::<256>::default();
                        let mut reference = BitStream::<256>::default();
                        for bit in 0..alignment {
                            actual.bit(bit % 3 == 0);
                            reference.bit(bit % 3 == 0);
                        }
                        match maximum {
                            9 => actual.values_prefix::<9>(&coefficients[..length]),
                            10 => actual.values_prefix::<10>(&coefficients[..length]),
                            _ => unreachable!(),
                        }
                        for &coefficient in &coefficients[..length] {
                            reference_value(&mut reference, i32::from(coefficient), maximum);
                        }
                        assert_eq!(
                            actual.finish(),
                            reference.finish(),
                            "maximum={maximum} alignment={alignment} length={length} pattern={pattern}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn prefix_batches_preserve_required_size_after_capacity_overflow() {
        let mut actual = BitStream::<7>::default();
        let mut reference = BitStream::<7>::default();
        actual.bit(true);
        reference.bit(true);
        actual.values_prefix::<10>(&[i16::MAX; 63]);
        for _ in 0..63 {
            reference_value(&mut reference, i32::from(i16::MAX), 10);
        }
        let actual = actual.finish();
        assert_eq!(actual, Err(Error::Size(158)));
        assert_eq!(actual, reference.finish());
    }

    // Independent scalar wire grammar for lookup and batched-writer checks.
    fn reference_value<const N: usize>(writer: &mut BitStream<N>, coefficient: i32, maximum: u32) {
        if coefficient == 0 {
            writer.bit(false);
        } else {
            let magnitude = coefficient.unsigned_abs().min((1 << maximum) - 1);
            let category = magnitude.ilog2() + 1;
            let residual = magnitude - (1 << (category - 1));
            writer.field(
                category,
                category < maximum,
                (residual << 1) | u32::from(coefficient > 0),
            );
        }
    }

    #[test]
    fn batched_tokens_match_scalar_fields_for_all_ac_lengths_and_saturation() {
        let mut random = 0x6142_8319u32;
        for maximum in [9, 10] {
            for length in 0..=63 {
                let coefficients: [i16; 63] = std::array::from_fn(|i| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    match i % 7 {
                        0 => 0,
                        1 => i16::MIN,
                        2 => i16::MAX,
                        _ => random as i16,
                    }
                });
                let mut actual = BitStream::<512>::default();
                match maximum {
                    9 => actual.values_triples::<9>(&coefficients[..length]),
                    10 => actual.values_triples::<10>(&coefficients[..length]),
                    _ => unreachable!(),
                }
                let mut reference = BitStream::<512>::default();
                for &coefficient in &coefficients[..length] {
                    reference_value(&mut reference, i32::from(coefficient), maximum);
                }
                assert_eq!(
                    actual.finish().unwrap(),
                    reference.finish().unwrap(),
                    "length={length} maximum={maximum}"
                );
            }
        }
    }

    #[test]
    fn coefficient_codebooks_match_scalar_wire_grammar_and_saturation() {
        for maximum in [9, 10] {
            for coefficient in (-32_640i32..=32_640).chain([i32::MIN, i32::MAX]) {
                let mut actual = BitStream::<8>::default();
                actual.value(coefficient, maximum);
                let mut reference = BitStream::<8>::default();
                reference_value(&mut reference, coefficient, maximum);
                assert_eq!(
                    actual.finish().unwrap(),
                    reference.finish().unwrap(),
                    "coefficient={coefficient} maximum={maximum}"
                );
            }
        }
    }

    #[test]
    fn bounded_writer_matches_bitwise_reference_across_word_boundaries() {
        let mut writer = BitStream::<4096>::default();
        let mut reference = vec![0u8; 300 * 60 / 8];
        let mut used = 0usize;
        let mut random = 0x91827364u32;
        for index in 0..300 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            let count = index % 60 + 1;
            let random = (u64::from(random) << 32) | u64::from(random.rotate_left(13));
            let value = random & ((1u64 << count) - 1);
            writer.word(value, count);
            for bit in 0..count {
                reference[used / 8] |= (((value >> bit) & 1) as u8) << (used % 8);
                used += 1;
            }
        }
        reference.truncate(used.div_ceil(8));
        assert_eq!(writer.finish().unwrap(), reference);
    }

    #[test]
    fn bounded_writer_reports_overflow_and_holds_maximum_ac_row() {
        let mut small = BitStream::<1>::default();
        small.word(0x1fffff, 21);
        assert_eq!(small.finish(), Err(Error::Size(3)));
        let mut full_word = BitStream::<7>::default();
        for _ in 0..4 {
            full_word.word(0xffff, 16);
        }
        assert_eq!(full_word.finish(), Err(Error::Size(8)));
        let mut row = BitStream::<4096>::default();
        for _ in 0..8 {
            for limit in [10, 10, 9] {
                match limit {
                    9 => row.values::<9>(&[-511; 63]),
                    10 => row.values::<10>(&[-1023; 63]),
                    _ => unreachable!(),
                }
            }
        }
        assert_eq!(row.finish().unwrap().len(), 3654);
    }

    #[test]
    fn noise_strips_stay_within_record_size_and_preserve_offsets() {
        let mut random = 0x12345678u32;
        for _ in 0..64 {
            let pixels = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    random as u8
                })
            });
            let strip = encode_strip(RidgeProfile::Balanced, 64, 16, &pixels).unwrap();
            let first = u16::from_le_bytes(strip.bytes[10..12].try_into().unwrap()) as usize;
            let second = u16::from_le_bytes(strip.bytes[12..14].try_into().unwrap()) as usize;
            assert!(first >= 18 && first <= second && second <= strip.bytes.len());
            assert!(strip.bytes.len() <= Strip::MAX_BYTES);
            assert_eq!((first % 2, second % 2, strip.bytes.len() % 2), (0, 0, 0));
        }
    }

    #[test]
    fn wide_field_and_escape_vectors_distinguish_payload_order_and_ceiling() {
        let mut bits = BitStream::<256>::default();
        // +5: category3, unary1110 then offset01 and positive1 => 1110011.
        bits.value(5, 9);
        bits.bit(false);
        assert_eq!(bits.finish().unwrap(), [0x67]);
        let mut bits = BitStream::<256>::default();
        // -7 at category ceiling3: no unary zero; residual11 and sign0.
        bits.value(-7, 3);
        let expected = bits.finish().unwrap();
        assert_eq!(expected, [0x1f]);
        let mut saturated = BitStream::<256>::default();
        saturated.value(-123, 3);
        assert_eq!(saturated.finish().unwrap(), expected);
    }

    #[test]
    fn negative_quantizer_ties_and_fine_truncation_have_distinct_rounding() {
        let mut raw = [0; 64];
        raw[0] = -32;
        raw[1] = -8;
        raw[3] = -16;
        raw[16] = -1;
        raw[48] = -2;
        let chroma = quantize(RidgeProfile::Balanced, raw, false);
        let luma = quantize(RidgeProfile::Balanced, raw, true);
        assert_eq!(
            [chroma.values[0], chroma.values[1], chroma.values[3]],
            [0, 0, 0]
        );
        assert_eq!(
            [
                luma.values[0],
                luma.values[1],
                luma.values[3],
                luma.values[16],
                luma.values[48]
            ],
            [-2, 0, 0, 0, 0]
        );
    }

    #[test]
    fn flat_strip_has_no_ac_and_predictors_cross_the_row_boundary() {
        let black = encode_strip(RidgeProfile::Balanced, 64, 16, &[[0; 4]; 1024]).unwrap();
        assert_eq!(black.bytes.len(), 54);
        assert_eq!(
            &black.bytes[..16],
            &[1, 0x28, 64, 0, 16, 0, 0, 0, 0, 0, 54, 0, 54, 0, 0, 0]
        );
        // Wide flat significance starts 00 111111 0 000000 (15 bits/block).
        assert_eq!(&black.bytes[16..20], &[0xfc, 0, 0x7e, 0]);
        let white = encode_strip(RidgeProfile::Balanced, 0, 0, &[[255; 4]; 1024]).unwrap();
        // One nonzero DC token adds19 bits compared to black's first Y zero;
        // unchanged white in row2 reuses the predictor, rather than resetting it.
        assert_eq!(white.bytes.len(), 58);
        assert_eq!(
            u16::from_le_bytes(white.bytes[10..12].try_into().unwrap()),
            58
        );
        assert_eq!(
            u16::from_le_bytes(white.bytes[12..14].try_into().unwrap()),
            58
        );
        assert!(matches!(
            encode_strip(RidgeProfile::Balanced, 1, 0, &[[0; 4]; 1024]),
            Err(Error::Coordinates)
        ));
    }
}

#[cfg(test)]
mod grammar_checks {
    use super::*;
    use crate::haar::diagnostic::{decode_strip, Rounding};

    #[test]
    fn gradient_decodes_to_analytical_dc_and_all_ac_coefficients() {
        let pixels = std::array::from_fn(|p| {
            let value = (p % 64 + p / 64) as u8;
            [value, value, value, 255]
        });
        let strip = encode_strip(RidgeProfile::Balanced, 0, 0, &pixels).unwrap();
        let decoded =
            decode_strip(RidgeProfile::Balanced, strip.as_bytes(), Rounding::Nearest).unwrap();
        assert_eq!(decoded.pixels, pixels);
        for (block, coefficients) in decoded.blocks.iter().enumerate() {
            assert_eq!(coefficients.cr, [0; 64]);
            assert_eq!(coefficients.cb, [0; 64]);
            // Independent analytical values for the unnormalized x+y ramp.
            assert_eq!(
                coefficients.y[0],
                64 * (block % 8 * 8 + block / 8 * 8 + 7) as i32
            );
            for index in 1..64 {
                let expected = match index {
                    1 | 2 => -128,
                    4..=11 => -16,
                    16..=47 => -2,
                    _ => 0,
                };
                assert_eq!(coefficients.y[index], expected);
            }
        }
    }
}
