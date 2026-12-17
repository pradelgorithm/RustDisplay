//! Offline Ridge video records. Encoded bytes are never submitted implicitly.

use super::{
    codec::{haar, RidgeProfile},
    wire,
};
use std::borrow::Cow;
mod arm;
mod damage;
mod hints;
mod raster;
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
    capture: Option<&'a crate::FrameMeta>,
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
            capture: None,
            pixels: SurfacePixels::Borrowed { row_bytes, bytes },
        })
    }

    /// Use only with metadata from the same capture callback. Dirty
    /// rectangles must cover all changed pixels in surface pixel coordinates.
    /// Call new() instead when that contract cannot be guaranteed.
    pub fn from_capture(meta: &'a crate::FrameMeta, bytes: &'a [u8]) -> Result<Self, Error> {
        if meta.format != crate::PixelFormat::Bgra8 {
            return Err(Error::Surface);
        }
        let mut surface = Self::new(
            u16::try_from(meta.width).map_err(|_| Error::Surface)?,
            u16::try_from(meta.height).map_err(|_| Error::Surface)?,
            meta.bytes_per_row,
            bytes,
        )?;
        surface.capture = Some(meta);
        Ok(surface)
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
            capture: None,
            pixels: SurfacePixels::Solid(pixel),
        })
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// Reject impossible full frames before allocating slots or encoding.
    /// Even the shortest main stream needs 16 blocks × 3 planes × two
    /// one-bit fields (extent and DC). Add 18 strip bytes, its 2-byte
    /// length, at least one record header per band and the frame trailer.
    fn check_full_budget(&self, budget: usize) -> Result<(), Error> {
        let columns = usize::from(self.width).div_ceil(64);
        let rows = usize::from(self.height).div_ceil(16);
        // Both dimensions are u16, so this bound also fits a 32-bit usize.
        let minimum = rows * (columns * (12 + 18 + 2) + 16) + 96;
        if minimum > budget {
            return Err(Error::Budget(budget));
        }
        Ok(())
    }

    fn tile(&self, left: usize, top: usize) -> [[u8; 4]; 1024] {
        let width = usize::from(self.width).saturating_sub(left).min(64);
        let height = usize::from(self.height).saturating_sub(top).min(16);
        let mut pixels = [[0; 4]; 1024];
        if width == 64 && height == 16 {
            // Fixed-size, complete rows let the compiler inline all 256-byte
            // copies and avoid clearing a tile that is fully overwritten.
            match self.pixels {
                SurfacePixels::Solid(pixel) => return [pixel; 1024],
                SurfacePixels::Borrowed { row_bytes, bytes } => {
                    for (row, dst) in pixels.as_flattened_mut().chunks_exact_mut(256).enumerate() {
                        let start = (top + row) * row_bytes + left * 4;
                        dst.copy_from_slice(&bytes[start..start + 256]);
                    }
                    return pixels;
                }
            }
        }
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
    fn tile_matches(&self, left: usize, top: usize, cached: &CachedPixels) -> bool {
        let width = usize::from(self.width).saturating_sub(left).min(64);
        let height = usize::from(self.height).saturating_sub(top).min(16);
        let solid_row;
        let (pixels, stride): (&[[u8; 4]], usize) = match cached {
            CachedPixels::Raster => return false,
            CachedPixels::Raw(tile) => (tile.as_slice(), 64),
            CachedPixels::Solid(pixel) => {
                if let SurfacePixels::Solid(actual) = self.pixels {
                    return actual == *pixel;
                }
                solid_row = [*pixel; 64];
                (&solid_row, 0)
            }
        };
        for row in 0..height {
            let expected = &pixels[row * stride..row * stride + width];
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

    // A previously flat tile often just changes color. Validate the new
    // pixel directly in the locked rows instead of staging a 4 KiB tile.
    // Partial tiles need the normal zero padding before classification.
    fn full_tile_color(&self, left: usize, top: usize) -> Option<[u8; 4]> {
        if left + 64 > usize::from(self.width) || top + 16 > usize::from(self.height) {
            return None;
        }
        let pixel = match self.pixels {
            SurfacePixels::Solid(pixel) => return Some(pixel),
            SurfacePixels::Borrowed { row_bytes, bytes } => {
                let start = top * row_bytes + left * 4;
                bytes[start..start + 4].try_into().ok()?
            }
        };
        self.tile_matches(left, top, &CachedPixels::Solid(pixel))
            .then_some(pixel)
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

type Tile = [[u8; 4]; 1024];
enum CachedPixels {
    Raster,
    Solid([u8; 4]),
    Raw(Box<Tile>),
}

impl CachedPixels {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Solid(_) | Self::Raster => 0,
            Self::Raw(_) => TILE_BYTES,
        }
    }
    fn matches(&self, tile: &Tile) -> bool {
        match self {
            Self::Raster => false,
            Self::Raw(cached) => cached.as_ref() == tile,
            Self::Solid(pixel) => uniform(tile) == Some(*pixel),
        }
    }
}

// Test all four channels and all padding, including the last pixel. A cheap
// first-pair check avoids a long comparison for most non-uniform sources.
fn uniform(tile: &Tile) -> Option<[u8; 4]> {
    (tile[0] == tile[1] && tile[..1023] == tile[1..]).then_some(tile[0])
}

fn encode_tile(
    profile: RidgeProfile,
    x: u16,
    y: u16,
    pixels: &Tile,
    previous: Option<haar::Strip>,
) -> Result<(haar::Strip, Option<[u8; 4]>), Error> {
    let solid = uniform(pixels);
    let strip = match solid {
        Some(pixel) => haar::encode_solid_strip(profile, x, y, pixel, previous)?,
        None => haar::encode_strip_reusing(profile, x, y, pixels, previous)?,
    };
    Ok((strip, solid))
}

struct CachedStrip {
    pixels: CachedPixels,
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
        if connector > 1 {
            return Err(Error::Connector);
        }
        surface.check_full_budget(max_output_bytes)?;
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
    ) -> Result<Cow<'_, haar::Strip>, Error> {
        let unchanged = self
            .slots
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|cached| cached.pixels.matches(pixels));
        if unchanged {
            return Ok(Cow::Borrowed(&self.slots[index].as_ref().unwrap().strip));
        }
        if let Some(slot) = self.slots.get_mut(index) {
            self.retained -= cached_size(slot);
            let (strip, size) = replace_strip(
                slot,
                self.profile,
                x,
                y,
                pixels,
                self.budget - self.retained,
            )?;
            self.retained += size;
            return Ok(strip);
        }
        let (strip, _) = encode_tile(self.profile, x, y, pixels, None)?;
        Ok(Cow::Owned(strip))
    }

    #[cfg(test)]
    fn refresh(&mut self, surface: &BgraSurface<'_>, workers: usize) -> Result<Vec<bool>, Error> {
        let mut changed = vec![
            false;
            usize::from(surface.width).div_ceil(64)
                * usize::from(surface.height).div_ceil(16)
        ];
        self.refresh_into(surface, workers, &mut changed, hints::Scan::Full)?;
        Ok(changed)
    }

    /// Refresh a complete computational cache. Pixels remain borrowed from the
    /// locked capture buffer until all pool work completes. Only changed tiles
    /// are encoded; unchanged frames do not initialize or submit pool work.
    fn refresh_into(
        &mut self,
        surface: &BgraSurface<'_>,
        worker_limit: usize,
        changed: &mut [bool],
        scan: hints::Scan,
    ) -> Result<usize, Error> {
        let columns = usize::from(surface.width).div_ceil(64);
        let count = columns * usize::from(surface.height).div_ceil(16);
        if changed.len() != count {
            return Err(Error::Surface);
        }
        let differs = |index: usize| {
            !self
                .slots
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|cached| {
                    surface.tile_matches(index % columns * 64, index / columns * 16, &cached.pixels)
                })
        };
        let mut missed = 0;
        for (index, dirty) in changed.iter_mut().enumerate() {
            let candidate = *dirty;
            if scan == hints::Scan::Sparse && !candidate {
                continue;
            }
            *dirty = differs(index);
            if scan == hints::Scan::Audit && *dirty && !candidate {
                missed += 1;
            }
        }
        let mut dirty_count = changed.iter().filter(|&&dirty| dirty).count();
        if scan == hints::Scan::Sparse && dirty_count == 0 {
            // A nonempty report with no matching change could be in the
            // wrong coordinate space. Check the rest before declaring idle.
            for (index, dirty) in changed.iter_mut().enumerate() {
                *dirty = differs(index);
            }
            dirty_count = changed.iter().filter(|&&dirty| dirty).count();
            missed = dirty_count;
        }
        if dirty_count == 0 {
            return Ok(missed);
        }
        let complete_bytes = self.slots.len().checked_mul(
            TILE_BYTES + haar::Strip::MAX_BYTES + std::mem::size_of::<Option<CachedStrip>>(),
        );
        let workers = worker_limit.clamp(1, 8).min(self.slots.len().max(1));
        if dirty_count < 512
            || workers == 1
            || self.slots.len() != changed.len()
            || !complete_bytes.is_some_and(|size| size <= self.budget)
        {
            for (index, &dirty) in changed.iter().enumerate() {
                if dirty {
                    let x = (index % columns * 64) as u16;
                    let y = (index / columns * 16) as u16;
                    let pixels = surface.tile(usize::from(x), usize::from(y));
                    self.strip(index, x, y, &pixels)?;
                }
            }
            return Ok(missed);
        }
        let profile = self.profile;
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
                        if let Some(CachedStrip {
                            pixels: CachedPixels::Solid(old),
                            strip,
                        }) = slot
                        {
                            if let Some(pixel) =
                                surface.full_tile_color(usize::from(x), usize::from(y))
                            {
                                *strip = haar::encode_solid_strip(profile, x, y, pixel, None)?;
                                *old = pixel;
                                continue;
                            }
                        }
                        let pixels = surface.tile(usize::from(x), usize::from(y));
                        let _ = replace_strip(
                            slot,
                            profile,
                            x,
                            y,
                            &pixels,
                            TILE_BYTES + haar::Strip::MAX_BYTES,
                        )?;
                    }
                    Ok(())
                },
            )
        });
        self.retained = self.slots.len() * std::mem::size_of::<Option<CachedStrip>>()
            + self.slots.iter().map(cached_size).sum::<usize>();
        result?;
        Ok(missed)
    }
}

fn cached_size(slot: &Option<CachedStrip>) -> usize {
    slot.as_ref().map_or(0, |entry| {
        entry.pixels.heap_bytes() + entry.strip.heap_bytes()
    })
}

// Install a materialized tile for either serial or parallel refresh.
fn replace_strip<'a>(
    slot: &'a mut Option<CachedStrip>,
    profile: RidgeProfile,
    x: u16,
    y: u16,
    pixels: &Tile,
    available: usize,
) -> Result<(Cow<'a, haar::Strip>, usize), Error> {
    let (old_pixels, old_strip) = match slot.take() {
        Some(cached) => (Some(cached.pixels), Some(cached.strip)),
        None => (None, None),
    };
    let (strip, solid) = encode_tile(profile, x, y, pixels, old_strip)?;
    let size = strip.heap_bytes() + if solid.is_some() { 0 } else { TILE_BYTES };
    if size > available {
        return Ok((Cow::Owned(strip), 0));
    }
    let pixels = match (solid, old_pixels) {
        (Some(pixel), _) => CachedPixels::Solid(pixel),
        (None, Some(CachedPixels::Raw(mut buffer))) => {
            *buffer = *pixels;
            CachedPixels::Raw(buffer)
        }
        (None, _) => CachedPixels::Raw(Box::new(*pixels)),
    };
    let installed = slot.insert(CachedStrip { pixels, strip });
    Ok((Cow::Borrowed(&installed.strip), size))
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
    if cache.is_none() {
        surface.check_full_budget(max_output_bytes)?;
    }
    for (index, left, top, pixels) in surface.strips() {
        match cache.as_deref_mut() {
            Some(cache) => {
                let strip = cache.strip(index, left, top, &pixels)?;
                records.push(&strip)?;
            }
            None => {
                let (strip, _) = encode_tile(profile, left, top, &pixels, None)?;
                records.push(&strip)?;
            }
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
    // The open record lives in out. Its 16-byte header is filled on flush.
    open: Option<(usize, u16)>,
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
            open: None,
            connector,
            sequence,
            kind,
            budget,
        })
    }
    fn flush(&mut self) -> Result<(), Error> {
        if let Some((start, top)) = self.open.take() {
            let sub = u16::from(self.connector)
                | (((top / 16) & 1) << 4)
                | if self.kind == FrameKind::Running {
                    0x20
                } else {
                    0
                };
            let body = self.out.len() - start - 16;
            let padded = body.next_multiple_of(16);
            let header = wire::header(4, sub, (padded - body) as u16, 0, padded)?;
            self.out[start..start + 16].copy_from_slice(&header);
            // push has already reserved and charged padding.
            self.out.resize(start + 16 + padded, 0);
        }
        Ok(())
    }
    fn push(&mut self, strip: &haar::Strip) -> Result<(), Error> {
        let bytes = strip.as_bytes();
        let entry = 2 + bytes.len();
        if self
            .open
            .is_some_and(|(start, top)| top != strip.y() || self.out.len() - start + entry > 4080)
        {
            self.flush()?;
        }
        let header = if self.open.is_none() { 16 } else { 0 };
        let len = self.out.len();
        // All records start aligned. Reserve the entire eventual record
        // including its padding before changing the destination.
        let tail = len % 16;
        let additional = (tail + header + entry).next_multiple_of(16) - tail;
        reserve_output(&mut self.out, additional, self.budget)?;
        if self.open.is_none() {
            self.open = Some((len, strip.y()));
            self.out.extend_from_slice(&[0; 16]);
        }
        self.out
            .extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        self.out.extend_from_slice(bytes);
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

// Independent buffered reference for the single-pass record builder.
#[cfg(test)]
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
    fn direct_records_match_buffered_framing_and_exact_budget() {
        for kind in [FrameKind::Opening, FrameKind::Running] {
            let mut reference = Vec::new();
            let mut strips = Vec::new();
            for y in [0, 16, 32] {
                let mut body = Vec::new();
                let sub =
                    1 | (((y / 16) & 1) << 4) | if kind == FrameKind::Running { 0x20 } else { 0 };
                for n in 0..96u16 {
                    let strip = haar::encode_solid_strip(
                        RidgeProfile::Balanced,
                        n * 64,
                        y,
                        [n as u8, 0, 255, 255],
                        None,
                    )
                    .unwrap();
                    let payload = strip.as_bytes();
                    if (18 + body.len() + payload.len()).next_multiple_of(16) > 4080 {
                        finish_record(&mut reference, sub, &body, usize::MAX).unwrap();
                        body.clear();
                    }
                    body.extend_from_slice(&(payload.len() as u16).to_le_bytes());
                    body.extend_from_slice(payload);
                    strips.push(strip);
                }
                finish_record(&mut reference, sub, &body, usize::MAX).unwrap();
            }
            reference.extend_from_slice(&frame_trailer(1, 255).unwrap());
            let encode = |budget| {
                encode_strips(
                    strips.iter().map(Ok),
                    1,
                    255,
                    kind,
                    budget,
                    vec![0xff; budget],
                )
            };
            assert_eq!(encode(reference.len()).unwrap(), reference);
            assert!(matches!(encode(reference.len() - 1), Err(Error::Budget(_))));
            let mut records = FrameRecords::new(1, 255, kind, 79).unwrap();
            assert!(matches!(records.push(&strips[0]), Err(Error::Budget(79))));
            assert!(records.out.is_empty() && records.open.is_none());
        }
    }

    #[test]
    fn impossible_full_budget_rejects_before_work_or_cache_allocation() {
        let huge = BgraSurface::solid(u16::MAX, u16::MAX, [255; 4]).unwrap();
        let mut cache = FrameEncoder::new(RidgeProfile::Balanced, 64 * 1024 * 1024);
        let limit = 64 * 1024 * 1024;
        assert!(matches!(
            cache.encode(&huge, 0, 0, FrameKind::Running, limit),
            Err(Error::Budget(_))
        ));
        assert!(cache.dimensions.is_none() && cache.slots.is_empty() && cache.workers.is_none());
        assert!(matches!(
            encode_frame(
                RidgeProfile::Balanced,
                &huge,
                0,
                0,
                FrameKind::Running,
                limit
            ),
            Err(Error::Budget(_))
        ));
    }

    #[test]
    fn compact_pixels_expand_and_release_without_losing_alpha_or_edge_padding() {
        let mut source = [[21; 4]; 1024];
        let mut cache = FrameEncoder::new(RidgeProfile::ChromaDetail, 65536);
        cache.reset((64, 16));
        for (step, alpha) in [21, 21, 22, 22, 21].into_iter().enumerate() {
            source[1023][3] = alpha;
            let surface = BgraSurface::new(64, 16, 256, source.as_flattened()).unwrap();
            assert_eq!(cache.refresh(&surface, 1).unwrap(), [step % 2 == 0]);
            let slot = cache.slots[0].as_ref().unwrap();
            assert_eq!(
                slot.pixels.heap_bytes(),
                if alpha == 21 { 0 } else { TILE_BYTES }
            );
            assert_eq!(
                cache.retained,
                std::mem::size_of::<Option<CachedStrip>>()
                    + slot.pixels.heap_bytes()
                    + slot.strip.heap_bytes()
            );
            assert_eq!(
                slot.strip.as_bytes(),
                haar::encode_strip(cache.profile, 0, 0, &source)
                    .unwrap()
                    .as_bytes()
            );
        }
        let edge = BgraSurface::solid(63, 16, [21; 4]).unwrap();
        cache.reset(edge.dimensions());
        cache.refresh(&edge, 1).unwrap();
        assert!(matches!(
            cache.slots[0].as_ref().unwrap().pixels,
            CachedPixels::Raw(_)
        ));
    }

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
    fn parallel_flat_recolor_matches_materialized_tiles_with_padding_and_alpha() {
        let mut cache = FrameEncoder::new(RidgeProfile::Balanced, 16 * 1024 * 1024);
        let (width, height) = (2049, 257);
        let stride = (width as usize + 3) * 4;
        cache.reset((width, height));
        for step in 0..4u8 {
            let mut bytes = vec![step; stride * height as usize];
            for row in bytes.chunks_exact_mut(stride) {
                row[width as usize * 4..].fill(99);
            }
            if step == 2 {
                // The last alpha in the first tile breaks the uniform run.
                bytes[15 * stride + 63 * 4 + 3] ^= 1;
            }
            let surface = BgraSurface::new(width, height, stride, &bytes).unwrap();
            assert_eq!(
                surface.full_tile_color(0, 0),
                (step != 2).then_some([step; 4])
            );
            assert!(surface.full_tile_color(2048, 0).is_none());
            assert!(surface.full_tile_color(0, 256).is_none());
            assert!(cache.refresh(&surface, 8).unwrap().iter().all(|&v| v));
            for (index, x, y, tile) in surface.strips() {
                let cached = cache.slots[index].as_ref().unwrap();
                assert!(cached.pixels.matches(&tile));
                let expected = haar::encode_strip(cache.profile, x, y, &tile).unwrap();
                assert_eq!(cached.strip.as_bytes(), expected.as_bytes());
            }
        }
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
