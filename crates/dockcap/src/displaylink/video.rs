//! Offline Ridge video records. Encoded bytes are never submitted implicitly.

use super::{
    codec::{haar, RidgeProfile},
    wire,
};
use std::borrow::Cow;
mod arm;
mod damage;
mod workers;
pub use arm::{decoder_configuration, encode_opening, ArmTokens};
pub use damage::{DamageEncoder, PreparedUpdate, RefreshedSurface};
use rayon::prelude::*;
use workers::EncodingWorkers;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot reserve bounded frame output: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error(transparent)]
    Cipher(#[from] super::auth::CipherError),
    #[error("BGRA surface has invalid geometry, stride or byte coverage")]
    Surface,
    #[error("Ridge supports connector indices 0 and 1")]
    Connector,
    #[error("encoded frame exceeds caller's {0}-byte output budget")]
    Budget(usize),
    #[error(transparent)]
    Strip(#[from] haar::Error),
    #[error(transparent)]
    Wire(#[from] wire::Error),
    #[error("a prepared video update still awaits acknowledgment")]
    PendingUpdate,
    #[error("video update acknowledgment does not match the retained preparation")]
    UpdateIdentity,
    #[error("video update generation would wrap")]
    UpdateCounter,
    #[error("could not start video encoding worker pool: {0}")]
    WorkerStart(#[from] rayon::ThreadPoolBuildError),
    #[error("video encoding worker panicked")]
    WorkerPanicked,
}

/// Validated borrowed BGRA surface; rows may include caller-owned padding.
pub struct BgraSurface<'a> {
    width: u16,
    height: u16,
    pixels: SurfacePixels<'a>,
}

enum SurfacePixels<'a> {
    Borrowed { row_bytes: usize, bytes: &'a [u8] },
    Solid([u8; 4]),
}

impl<'a> BgraSurface<'a> {
    pub fn new(width: u16, height: u16, row_bytes: usize, bytes: &'a [u8]) -> Result<Self, Error> {
        let used = usize::from(width) * 4;
        if width == 0 || height == 0 || row_bytes < used {
            return Err(Error::Surface);
        }
        let coverage = row_bytes
            .checked_mul(usize::from(height) - 1)
            .and_then(|n| n.checked_add(used))
            .ok_or(Error::Surface)?;
        if coverage > bytes.len() {
            return Err(Error::Surface);
        }
        Ok(Self {
            width,
            height,
            pixels: SurfacePixels::Borrowed { row_bytes, bytes },
        })
    }

    /// A solid source used for test patterns and shutdown, without allocating
    /// an uncompressed framebuffer merely to read the same pixel repeatedly.
    pub fn solid(width: u16, height: u16, pixel: [u8; 4]) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Surface);
        }
        Ok(Self {
            width,
            height,
            pixels: SurfacePixels::Solid(pixel),
        })
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn tile(&self, left: usize, top: usize) -> [[u8; 4]; 1024] {
        let mut pixels = [[0; 4]; 1024];
        let width = usize::from(self.width).saturating_sub(left).min(64);
        let height = usize::from(self.height).saturating_sub(top).min(16);
        if width == 0 || height == 0 {
            return pixels;
        }
        for row in 0..height {
            let target = &mut pixels[row * 64..row * 64 + width];
            match self.pixels {
                SurfacePixels::Solid(pixel) => target.fill(pixel),
                SurfacePixels::Borrowed { row_bytes, bytes } => {
                    let start = (top + row) * row_bytes + left * 4;
                    target
                        .as_flattened_mut()
                        .copy_from_slice(&bytes[start..start + width * 4]);
                }
            }
        }
        pixels
    }

    // Cache tiles are produced only by tile(), which zero-pads edge pixels.
    // Compare the visible rows in place rather than copying and clearing 4KiB
    // of scratch pixels for every tile just to learn whether it changed.
    fn tile_matches(&self, left: usize, top: usize, cached: &[[u8; 4]; 1024]) -> bool {
        let width = usize::from(self.width).saturating_sub(left).min(64);
        let height = usize::from(self.height).saturating_sub(top).min(16);
        for row in 0..height {
            let expected = &cached[row * 64..row * 64 + width];
            let same = match self.pixels {
                SurfacePixels::Solid(pixel) => expected.iter().all(|&value| value == pixel),
                SurfacePixels::Borrowed { row_bytes, bytes } => {
                    let start = (top + row) * row_bytes + left * 4;
                    expected.as_flattened() == &bytes[start..start + width * 4]
                }
            };
            if !same {
                return false;
            }
        }
        true
    }

    fn strips(&self) -> impl Iterator<Item = (usize, u16, u16, [[u8; 4]; 1024])> + '_ {
        let columns = usize::from(self.width).div_ceil(64);
        let count = columns * usize::from(self.height).div_ceil(16);
        (0..count).map(move |index| {
            let left = index % columns * 64;
            let top = index / columns * 16;
            (index, left as u16, top as u16, self.tile(left, top))
        })
    }
}

fn reserve_output(out: &mut Vec<u8>, additional: usize, budget: usize) -> Result<(), Error> {
    let required = out
        .len()
        .checked_add(additional)
        .filter(|&n| n <= budget)
        .ok_or(Error::Budget(budget))?;
    if required > out.capacity() {
        // Preserve geometric growth while charging requested capacity against
        // the output budget. Allocator overhead is a separate native cost.
        let target = required.max(out.capacity().saturating_mul(2)).min(budget);
        out.try_reserve_exact(target - out.len())?;
    }
    Ok(())
}

fn append(out: &mut Vec<u8>, bytes: &[u8], budget: usize) -> Result<(), Error> {
    reserve_output(out, bytes.len(), budget)?;
    out.extend_from_slice(bytes);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Opening,
    Running,
}

struct CachedStrip {
    pixels: Box<[[u8; 4]; 1024]>,
    strip: haar::Strip,
}
const TILE_BYTES: usize = std::mem::size_of::<[[u8; 4]; 1024]>();

/// Exact-pixel memoization only: every output remains a complete frame. Cache
/// entries never describe device state and remain valid after a failed encode.
/// Retained pixel/strip storage and slot metadata share the explicit byte cap.
pub struct FrameEncoder {
    profile: RidgeProfile,
    dimensions: Option<(u16, u16)>,
    slots: Box<[Option<CachedStrip>]>,
    retained: usize,
    budget: usize,
    workers: Option<EncodingWorkers>,
}

impl FrameEncoder {
    pub fn new(profile: RidgeProfile, max_cache_bytes: usize) -> Self {
        Self {
            profile,
            dimensions: None,
            slots: Box::new([]),
            retained: 0,
            budget: max_cache_bytes,
            workers: None,
        }
    }

    pub fn encode(
        &mut self,
        surface: &BgraSurface<'_>,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        max_output_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        self.reset(surface.dimensions());
        encode_frame_inner(
            self.profile,
            surface,
            connector,
            sequence,
            kind,
            max_output_bytes,
            Some(self),
        )
    }

    fn reset(&mut self, dimensions: (u16, u16)) {
        if self.dimensions != Some(dimensions) {
            self.slots = Box::new([]);
            self.retained = 0;
            self.dimensions = Some(dimensions);
            let count =
                usize::from(dimensions.0).div_ceil(64) * usize::from(dimensions.1).div_ceil(16);
            let metadata = count * std::mem::size_of::<Option<CachedStrip>>();
            if metadata <= self.budget {
                self.slots = std::iter::repeat_with(|| None).take(count).collect();
                self.retained = metadata;
            }
        }
    }

    fn strip(
        &mut self,
        index: usize,
        x: u16,
        y: u16,
        pixels: &[[u8; 4]; 1024],
    ) -> Result<(Cow<'_, haar::Strip>, bool), Error> {
        let unchanged = self
            .slots
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|cached| cached.pixels.as_ref() == pixels);
        if unchanged {
            return Ok((
                Cow::Borrowed(&self.slots[index].as_ref().unwrap().strip),
                false,
            ));
        }
        let strip = haar::encode_strip(self.profile, x, y, pixels)?;
        if let Some(slot) = self.slots.get_mut(index) {
            let old_size = cached_size(slot);
            let retained_without_slot = self.retained - old_size;
            let (strip, size) = replace_strip(
                slot,
                pixels,
                strip,
                self.budget.saturating_sub(retained_without_slot),
            );
            self.retained = retained_without_slot + size;
            return Ok((strip, true));
        }
        Ok((Cow::Owned(strip), true))
    }

    /// Refresh a complete computational cache. Pixels remain borrowed from the
    /// locked capture buffer until all pool work completes. Only changed tiles
    /// are encoded; unchanged frames do not initialize or submit pool work.
    fn refresh(
        &mut self,
        surface: &BgraSurface<'_>,
        worker_limit: usize,
    ) -> Result<Vec<bool>, Error> {
        let columns = usize::from(surface.width).div_ceil(64);
        let count = columns * usize::from(surface.height).div_ceil(16);
        let changed: Vec<_> = (0..count)
            .map(|index| {
                !self
                    .slots
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_some_and(|cached| {
                        surface.tile_matches(
                            index % columns * 64,
                            index / columns * 16,
                            &cached.pixels,
                        )
                    })
            })
            .collect();
        let dirty_count = changed.iter().filter(|&&dirty| dirty).count();
        let complete_bytes = self.slots.len().checked_mul(
            TILE_BYTES + haar::Strip::MAX_BYTES + std::mem::size_of::<Option<CachedStrip>>(),
        );
        let workers = worker_limit.clamp(1, 8).min(self.slots.len().max(1));
        if dirty_count < 512
            || workers == 1
            || self.slots.len() != changed.len()
            || !complete_bytes.is_some_and(|size| size <= self.budget)
        {
            let columns = usize::from(surface.width).div_ceil(64);
            for (index, &dirty) in changed.iter().enumerate() {
                if dirty {
                    let x = (index % columns * 64) as u16;
                    let y = (index / columns * 16) as u16;
                    let pixels = surface.tile(usize::from(x), usize::from(y));
                    self.strip(index, x, y, &pixels)?;
                }
            }
            return Ok(changed);
        }
        let profile = self.profile;
        let columns = usize::from(surface.width).div_ceil(64);
        // Each disjoint chunk has its worst-case cache reserve. Reuse the
        // bounded owned pool; no producer queue or capture-buffer copy escapes
        // the synchronous install call, including errors and worker panics.
        if self.workers.as_ref().map(EncodingWorkers::len) != Some(workers) {
            // Reconfiguration retires and joins the old workers before admission.
            drop(self.workers.take());
            self.workers = Some(EncodingWorkers::new(workers)?);
        }
        const WORK_CHUNK: usize = 64;
        let slots = &mut self.slots;
        let result = self.workers.as_ref().unwrap().run(|| {
            slots.par_chunks_mut(WORK_CHUNK).enumerate().try_for_each(
                |(chunk, slots)| -> Result<(), Error> {
                    let start = chunk * WORK_CHUNK;
                    for (offset, slot) in slots.iter_mut().enumerate() {
                        let index = start + offset;
                        if !changed[index] {
                            continue;
                        }
                        let x = (index % columns * 64) as u16;
                        let y = (index / columns * 16) as u16;
                        let pixels = surface.tile(usize::from(x), usize::from(y));
                        let encoded = haar::encode_strip(profile, x, y, &pixels)?;
                        let _ = replace_strip(
                            slot,
                            &pixels,
                            encoded,
                            TILE_BYTES + haar::Strip::MAX_BYTES,
                        );
                    }
                    Ok(())
                },
            )
        });
        self.retained = self.slots.len() * std::mem::size_of::<Option<CachedStrip>>()
            + self.slots.iter().map(cached_size).sum::<usize>();
        result?;
        Ok(changed)
    }
}

fn cached_size(slot: &Option<CachedStrip>) -> usize {
    slot.as_ref()
        .map_or(0, |entry| TILE_BYTES + entry.strip.as_bytes().len())
}

// The sole cache-installation rule, shared by serial and parallel refresh.
fn replace_strip<'a>(
    slot: &'a mut Option<CachedStrip>,
    pixels: &[[u8; 4]; 1024],
    strip: haar::Strip,
    available: usize,
) -> (Cow<'a, haar::Strip>, usize) {
    let size = TILE_BYTES + strip.as_bytes().len();
    if size <= available {
        match slot {
            Some(cached) => {
                *cached.pixels = *pixels;
                cached.strip = strip;
            }
            None => {
                *slot = Some(CachedStrip {
                    pixels: Box::new(*pixels),
                    strip,
                })
            }
        }
        (Cow::Borrowed(&slot.as_ref().unwrap().strip), size)
    } else {
        *slot = None;
        (Cow::Owned(strip), 0)
    }
}

/// Encode one full Ridge frame in raster order, followed by its three closing
/// records. Record strides are at most4080, aligned to16, and never cross a
/// 16-pixel band. `sequence` is a zero-based logical frame number, not the cipher
/// block counter. The caller's output budget is enforced before each append.
pub fn encode_frame(
    profile: RidgeProfile,
    surface: &BgraSurface<'_>,
    connector: u8,
    sequence: u32,
    kind: FrameKind,
    max_output_bytes: usize,
) -> Result<Vec<u8>, Error> {
    encode_frame_inner(
        profile,
        surface,
        connector,
        sequence,
        kind,
        max_output_bytes,
        None,
    )
}

fn encode_frame_inner(
    profile: RidgeProfile,
    surface: &BgraSurface<'_>,
    connector: u8,
    sequence: u32,
    kind: FrameKind,
    max_output_bytes: usize,
    mut cache: Option<&mut FrameEncoder>,
) -> Result<Vec<u8>, Error> {
    let mut records = FrameRecords::new(connector, sequence, kind, max_output_bytes)?;
    for (index, left, top, pixels) in surface.strips() {
        match cache.as_deref_mut() {
            Some(cache) => {
                let (strip, _) = cache.strip(index, left, top, &pixels)?;
                records.push(&strip)?;
            }
            None => records.push(&haar::encode_strip(profile, left, top, &pixels)?)?,
        }
    }
    records.finish()
}

fn encode_strips<'a>(
    strips: impl Iterator<Item = Result<&'a haar::Strip, Error>>,
    connector: u8,
    sequence: u32,
    kind: FrameKind,
    max_output_bytes: usize,
    output: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let mut records =
        FrameRecords::with_output(connector, sequence, kind, max_output_bytes, output)?;
    for strip in strips {
        records.push(strip?)?;
    }
    records.finish()
}

/// Own record framing while borrowing cached strips. No cloned strip is needed to serialize the same encoded content.
struct FrameRecords {
    out: Vec<u8>,
    body: Vec<u8>,
    top: Option<u16>,
    connector: u8,
    sequence: u32,
    kind: FrameKind,
    budget: usize,
}
impl FrameRecords {
    fn new(connector: u8, sequence: u32, kind: FrameKind, budget: usize) -> Result<Self, Error> {
        Self::with_output(connector, sequence, kind, budget, Vec::new())
    }

    fn with_output(
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        budget: usize,
        mut output: Vec<u8>,
    ) -> Result<Self, Error> {
        if output.capacity() > budget {
            output = Vec::new();
        }
        output.clear();
        if connector > 1 {
            return Err(Error::Connector);
        }
        Ok(Self {
            out: output,
            body: Vec::new(),
            top: None,
            connector,
            sequence,
            kind,
            budget,
        })
    }
    fn flush(&mut self) -> Result<(), Error> {
        if let Some(top) = self.top {
            let sub = u16::from(self.connector)
                | (((top / 16) & 1) << 4)
                | if self.kind == FrameKind::Running {
                    0x20
                } else {
                    0
                };
            finish_record(&mut self.out, sub, &self.body, self.budget)?;
            self.body.clear();
        }
        Ok(())
    }
    fn push(&mut self, strip: &haar::Strip) -> Result<(), Error> {
        let bytes = strip.as_bytes();
        if self.top.is_some_and(|top| {
            top != strip.y() || (18 + self.body.len() + bytes.len()).next_multiple_of(16) > 4080
        }) {
            self.flush()?;
        }
        self.top = Some(strip.y());
        self.body
            .extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        self.body.extend_from_slice(bytes);
        Ok(())
    }
    fn finish(mut self) -> Result<Vec<u8>, Error> {
        self.flush()?;
        append(
            &mut self.out,
            &frame_trailer(self.connector, self.sequence)?,
            self.budget,
        )?;
        Ok(self.out)
    }
}

/// Restate only the trailer on a frame produced by this encoder. Reusing an
/// unchanged encoded surface avoids repeating Haar work during carrier/buffer
/// presentations; the codec retains ownership of trailer layout.
pub(crate) fn restate_frame(frame: &mut [u8], connector: u8, sequence: u32) -> Result<(), Error> {
    let start = frame.len().checked_sub(96).ok_or(Error::Surface)?;
    frame[start..].copy_from_slice(&frame_trailer(connector, sequence)?);
    Ok(())
}

fn finish_record(out: &mut Vec<u8>, sub: u16, body: &[u8], budget: usize) -> Result<(), Error> {
    let padding = (16 - body.len() % 16) % 16;
    let header = wire::header(4, sub, padding as u16, 0, body.len() + padding)?;
    reserve_output(out, header.len() + body.len() + padding, budget)?;
    out.extend_from_slice(&header);
    out.extend_from_slice(body);
    out.resize(out.len() + padding, 0);
    Ok(())
}

/// Ridge's three-record presentation trailer, including the wrapping one-byte
/// frame number and phases0/2/4. Its sequence field stays zero.
pub fn frame_trailer(connector: u8, sequence: u32) -> Result<[u8; 96], Error> {
    if connector > 1 {
        return Err(Error::Connector);
    }
    let phase = (sequence % 3) as u8 * 2;
    let next = (phase + 2) % 6;
    let mut trailer = [0; 96];
    for record in 0..3 {
        let mut body = [0; 16];
        let (sub, auxiliary) = if record == 0 {
            body[0] = 8;
            body[2] = 5;
            body[3] = phase;
            body[7] = phase * 4;
            body[9] = (sequence as u8).wrapping_add(1);
            (connector, 6)
        } else {
            body[0] = 10;
            body[2] = 4;
            body[3] = next;
            body[7] = next * 4;
            body[11] = phase * 4;
            (connector | if record == 2 { 0x10 } else { 0 }, 4)
        };
        let header = wire::header(4, u16::from(sub), auxiliary, 0, body.len())?;
        trailer[record * 32..record * 32 + 16].copy_from_slice(&header);
        trailer[record * 32 + 16..record * 32 + 32].copy_from_slice(&body);
    }
    Ok(trailer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_tile_scan_ignores_row_padding_and_checks_the_last_edge_pixel() {
        let mut source = vec![17; 288 * 17];
        let mut encoder = FrameEncoder::new(RidgeProfile::Balanced, 65536);
        encoder.reset((65, 17));
        let refresh = |encoder: &mut FrameEncoder, bytes: &[u8]| {
            encoder
                .refresh(&BgraSurface::new(65, 17, 288, bytes).unwrap(), 1)
                .unwrap()
        };
        assert_eq!(refresh(&mut encoder, &source), [true; 4]);
        for row in source.chunks_exact_mut(288) {
            row[260..].fill(99);
        }
        assert_eq!(refresh(&mut encoder, &source), [false; 4]);
        // The final alpha byte is still part of exact source-cache identity,
        // even though the opaque RGB codec does not transmit alpha.
        source[16 * 288 + 64 * 4 + 3] ^= 1;
        assert_eq!(refresh(&mut encoder, &source), [false, false, false, true]);
        assert_eq!(refresh(&mut encoder, &source), [false; 4]);
    }

    #[test]
    fn record_assembly_is_atomic_on_budget_failure_and_bounds_requested_capacity() {
        let mut output = Vec::new();
        for value in 0..17 {
            append(&mut output, &[value], 17).unwrap();
        }
        assert_eq!(output.len(), 17);
        assert!(output.capacity() <= 17);
        let before = output.clone();
        assert!(finish_record(&mut output, 1, &[9; 16], 48).is_err());
        assert_eq!(output, before);
        let mut output = Vec::new();
        finish_record(&mut output, 0x21, &[1, 2, 3], 32).unwrap();
        let record = wire::Envelope::parse(&output).unwrap();
        assert_eq!(record.identifier(), 0x21);
        assert_eq!(record.auxiliary(), 13);
        assert_eq!(&record.body()[..3], &[1, 2, 3]);
        assert_eq!(&record.body()[3..], &[0; 13]);
    }

    #[test]
    fn parallel_cache_refresh_matches_serial_for_changes_reversions_edges_and_resize() {
        for profile in RidgeProfile::ALL {
            let mut serial = FrameEncoder::new(profile, 16 * 1024 * 1024);
            let mut parallel = FrameEncoder::new(profile, 16 * 1024 * 1024);
            for step in 0..5 {
                let (width, height) = if step == 4 {
                    (2113u16, 273u16)
                } else {
                    (2049, 257)
                };
                let stride = (usize::from(width) + 7) * 4;
                let mut pixels = vec![197; stride * usize::from(height)];
                for y in 0..usize::from(height) {
                    for x in 0..usize::from(width) {
                        let start = y * stride + x * 4;
                        pixels[start..start + 4].copy_from_slice(&[
                            (x.wrapping_mul(7) + if step == 1 { 61 } else { 0 }) as u8,
                            y.wrapping_mul(11) as u8,
                            71,
                            255,
                        ]);
                    }
                }
                let surface = BgraSurface::new(width, height, stride, &pixels).unwrap();
                serial.reset(surface.dimensions());
                parallel.reset(surface.dimensions());
                assert_eq!(
                    serial.refresh(&surface, 1).unwrap(),
                    parallel.refresh(&surface, 8).unwrap()
                );
                let encode = |cache: &FrameEncoder| {
                    encode_strips(
                        cache
                            .slots
                            .iter()
                            .map(|slot| Ok(&slot.as_ref().unwrap().strip)),
                        1,
                        step,
                        FrameKind::Running,
                        16 * 1024 * 1024,
                        Vec::new(),
                    )
                    .unwrap()
                };
                assert_eq!(encode(&serial), encode(&parallel));
                assert_eq!(serial.retained, parallel.retained);
                assert!(parallel.retained <= parallel.budget);
            }
        }
    }

    #[test]
    fn parallel_damage_output_budget_failure_requires_complete_reprime() {
        let surface = BgraSurface::solid(2049, 257, [19, 82, 119, 255]).unwrap();
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 16 * 1024 * 1024);
        assert!(matches!(
            encoder.prepare(&surface, 1, 0, FrameKind::Running, false, 1),
            Err(Error::Budget(1))
        ));
        assert!(!encoder.has_replay());
        let update = encoder
            .prepare(&surface, 1, 1, FrameKind::Running, false, 16 * 1024 * 1024)
            .unwrap()
            .unwrap();
        assert!(update.is_keyframe());
        assert_eq!(
            update.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &surface,
                1,
                1,
                FrameKind::Running,
                16 * 1024 * 1024
            )
            .unwrap()
        );
        encoder.acknowledge(update).unwrap();
        assert!(encoder
            .prepare(&surface, 1, 2, FrameKind::Running, false, 16 * 1024 * 1024)
            .unwrap()
            .is_none());
    }

    #[test]
    fn cached_frames_match_full_encoder_after_pixel_padding_geometry_and_budget_changes() {
        for profile in RidgeProfile::ALL {
            let mut cache = FrameEncoder::new(profile, 65536);
            let mut bytes = vec![55; 132 * 4 * 19];
            for step in 0..7 {
                let (width, height) = if step == 5 { (65, 17) } else { (129, 19) };
                if step == 2 {
                    bytes[64 * 4 + 3] ^= 1;
                }
                if step == 3 {
                    bytes[132 * 4 * 16 + 128 * 4] ^= 127;
                }
                // Padding must not become pixel data or invalidate correct reuse.
                bytes[131 * 4] = step;
                let surface = BgraSurface::new(width, height, 132 * 4, &bytes).unwrap();
                let kind = if step % 2 == 0 {
                    FrameKind::Running
                } else {
                    FrameKind::Opening
                };
                let expected =
                    encode_frame(profile, &surface, step % 2, u32::from(step), kind, 65536)
                        .unwrap();
                if step == 4 {
                    assert!(matches!(
                        cache.encode(&surface, 0, 4, kind, 1),
                        Err(Error::Budget(1))
                    ));
                }
                assert_eq!(
                    cache
                        .encode(&surface, step % 2, u32::from(step), kind, 65536)
                        .unwrap(),
                    expected
                );
                assert!(cache.retained <= cache.budget);
            }
            let surface = BgraSurface::solid(129, 19, [11, 22, 33, 255]).unwrap();
            for budget in [0, 1, 200, 5000] {
                let mut cache = FrameEncoder::new(profile, budget);
                for _ in 0..2 {
                    assert_eq!(
                        cache
                            .encode(&surface, 1, 7, FrameKind::Running, 65536)
                            .unwrap(),
                        encode_frame(profile, &surface, 1, 7, FrameKind::Running, 65536).unwrap()
                    );
                    assert!(cache.retained <= budget);
                }
            }
        }
    }

    #[test]
    fn surface_checks_coverage_and_overflow_without_copying_or_reading_padding() {
        assert!(BgraSurface::new(0, 1, 4, &[0; 4]).is_err());
        assert!(BgraSurface::new(2, 1, 4, &[0; 8]).is_err());
        assert!(BgraSurface::new(1, 2, usize::MAX, &[0; 8]).is_err());
        assert!(BgraSurface::new(1, 2, 8, &[0; 11]).is_err());
        let bytes = [1, 2, 3, 4, 255, 255, 255, 255, 5, 6, 7, 8];
        let surface = BgraSurface::new(1, 2, 8, &bytes).unwrap();
        assert_eq!(surface.tile(0, 0)[64], [5, 6, 7, 8]);
        assert_eq!(surface.tile(0, 0)[1], [0; 4]);
    }

    #[test]
    fn detailed_band_splits_at_stride_cap_and_preserves_every_strip() {
        let mut random = 0x12345678u32;
        let pixels: Vec<u8> = (0..512 * 16 * 4)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as u8
            })
            .collect();
        let surface = BgraSurface::new(512, 16, 2048, &pixels).unwrap();
        let frame = encode_frame(
            RidgeProfile::Balanced,
            &surface,
            0,
            0,
            FrameKind::Opening,
            65536,
        )
        .unwrap();
        let mut remaining = &frame[..frame.len() - 96];
        let mut records = 0;
        let mut xs = Vec::new();
        while !remaining.is_empty() {
            let (record, rest) = wire::Envelope::split(remaining).unwrap();
            let stride = remaining.len() - rest.len();
            assert!(stride <= 4080 && stride % 16 == 0);
            let mut payload =
                &record.body()[..record.body().len() - usize::from(record.auxiliary())];
            while !payload.is_empty() {
                let length = usize::from(u16::from_le_bytes(payload[..2].try_into().unwrap()));
                assert!(length <= 4062);
                xs.push(u16::from_le_bytes(payload[4..6].try_into().unwrap()));
                payload = &payload[2 + length..];
            }
            records += 1;
            remaining = rest;
        }
        assert!(records > 1);
        assert_eq!(xs, [0, 64, 128, 192, 256, 320, 384, 448]);
    }

    #[test]
    fn full_frame_records_round_trip_lengths_bands_padding_and_limits() {
        let pixels = vec![0; 1920 * 33 * 4];
        let surface = BgraSurface::new(1920, 33, 1920 * 4, &pixels).unwrap();
        let frame = encode_frame(
            RidgeProfile::Balanced,
            &surface,
            1,
            255,
            FrameKind::Running,
            1024 * 1024,
        )
        .unwrap();
        let mut remaining = &frame[..frame.len() - 96];
        let mut count = 0;
        let mut bands = Vec::new();
        while !remaining.is_empty() {
            let (record, rest) = wire::Envelope::split(remaining).unwrap();
            let stride = remaining.len() - rest.len();
            assert!(stride <= 4080 && stride % 16 == 0);
            assert_eq!(record.message_type(), 4);
            assert_eq!(record.sequence(), 0);
            let pad = usize::from(record.auxiliary());
            assert!(pad < 16);
            let body = record.body();
            assert!(body[body.len() - pad..].iter().all(|&b| b == 0));
            let mut strips = &body[..body.len() - pad];
            let mut band = None;
            while !strips.is_empty() {
                let size = usize::from(u16::from_le_bytes(strips[..2].try_into().unwrap()));
                let strip = &strips[2..2 + size];
                assert_eq!(&strip[..2], &[1, 0x28]);
                let y = u16::from_le_bytes(strip[4..6].try_into().unwrap());
                assert_eq!(*band.get_or_insert(y), y);
                assert_eq!(record.identifier(), 0x21 | (((y / 16) & 1) << 4));
                count += 1;
                strips = &strips[2 + size..];
            }
            bands.push(band.unwrap());
            remaining = rest;
        }
        assert_eq!(bands, [0, 16, 32]);
        assert_eq!(count, 90);
        assert!(matches!(
            encode_frame(
                RidgeProfile::Balanced,
                &surface,
                1,
                0,
                FrameKind::Running,
                frame.len() - 1
            ),
            Err(Error::Budget(_))
        ));
        assert!(matches!(
            encode_frame(
                RidgeProfile::Balanced,
                &surface,
                2,
                0,
                FrameKind::Running,
                frame.len()
            ),
            Err(Error::Connector)
        ));
        let first = wire::Envelope::parse(&frame[frame.len() - 96..frame.len() - 64]).unwrap();
        assert_eq!(first.body()[9], 0); // one-byte frame counter wraps
    }
}
