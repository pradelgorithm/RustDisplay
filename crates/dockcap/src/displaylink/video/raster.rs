//! Row-major storage for large, textured damage surfaces. A cached pixel
//! lives here OR in a tile, never both. No capture buffer survives refresh.
use super::*;

type Band<'a> = (&'a mut [Option<CachedStrip>], &'a mut [u8]);
const TILE_ROW: usize = 64 * 4;
const GROUP: usize = 8;

#[derive(Default)]
pub(super) struct Raster {
    bytes: Vec<u8>,
    valid: bool,
}

impl Raster {
    pub(super) fn admit(surface: &BgraSurface<'_>) -> Self {
        let width = usize::from(surface.width);
        let height = usize::from(surface.height);
        let SurfacePixels::Borrowed { row_bytes, bytes } = surface.pixels else {
            return Self::default();
        };
        // DamageEncoder already reserved one 4 KiB pixel budget per tile.
        // Keep the compact tile cache for edges, small and mostly flat inputs.
        if width % 64 != 0 || width * height < 1024 * 512 {
            return Self::default();
        }
        let row_len = width * 4;
        let mut textured = 0;
        for row in bytes.chunks(row_bytes).take(height).step_by(16) {
            for tile in row[..row_len].chunks_exact(TILE_ROW) {
                textured += usize::from(tile[..TILE_ROW - 4] != tile[4..]);
            }
        }
        if textured * 2 < width / 64 * height.div_ceil(16) {
            return Self::default();
        }
        // 1080p ends halfway through a band. The tile materializer pads
        // the cache with zeros, but comparisons stop at the last visible row.
        let length = row_len * height.next_multiple_of(16);
        let mut data = Vec::new();
        if data.try_reserve_exact(length).is_err() {
            return Self::default();
        }
        data.resize(length, 0);
        Self {
            bytes: data,
            valid: false,
        }
    }

    pub(super) fn active(&self) -> bool {
        !self.bytes.is_empty()
    }

    // Compare adjacent 512-pixel runs in memory order. A mismatch
    // subdivides that run into its exact 64-pixel tile rows.
    fn compare(&self, surface: &BgraSurface<'_>, changed: &mut [bool]) {
        let columns = surface.width as usize / 64;
        let pitch = columns * TILE_ROW;
        let solid;
        let (bytes, stride) = match surface.pixels {
            SurfacePixels::Borrowed { row_bytes, bytes } => (bytes, row_bytes),
            SurfacePixels::Solid(pixel) => {
                solid = [pixel; GROUP * 64];
                (solid.as_flattened(), 0)
            }
        };
        for (band, flags) in changed.chunks_exact_mut(columns).enumerate() {
            flags.fill(false);
            for y in band * 16..(band * 16 + 16).min(usize::from(surface.height)) {
                for (group, dirty) in flags.chunks_mut(GROUP).enumerate() {
                    let x = group * GROUP * TILE_ROW;
                    let len = dirty.len() * TILE_ROW;
                    let p = y * pitch + x;
                    let s = if stride == 0 { 0 } else { y * stride + x };
                    let old = &self.bytes[p..p + len];
                    let new = &bytes[s..s + len];
                    if old != new {
                        for ((flag, a), b) in dirty
                            .iter_mut()
                            .zip(old.chunks_exact(TILE_ROW))
                            .zip(new.chunks_exact(TILE_ROW))
                        {
                            *flag = *flag || a != b;
                        }
                    }
                }
                if !flags.contains(&false) {
                    break;
                }
            }
        }
    }

    fn matches(&self, surface: &BgraSurface<'_>, index: usize) -> bool {
        let columns = surface.width as usize / 64;
        let x = index % columns * TILE_ROW;
        let top = index / columns * 16;
        let SurfacePixels::Borrowed { row_bytes, bytes } = surface.pixels else {
            return false;
        };
        (top..(top + 16).min(usize::from(surface.height))).all(|y| {
            let p = y * columns * TILE_ROW + x;
            let s = y * row_bytes + x;
            self.bytes[p..p + TILE_ROW] == bytes[s..s + TILE_ROW]
        })
    }

    pub(super) fn refresh(
        &mut self,
        cache: &mut FrameEncoder,
        surface: &BgraSurface<'_>,
        changed: &mut [bool],
        scan: hints::Scan,
        workers: usize,
    ) -> Result<usize, Error> {
        let mut missed = 0;
        if !self.valid {
            changed.fill(true);
        } else if scan == hints::Scan::Full {
            self.compare(surface, changed);
        } else {
            for (index, flag) in changed.iter_mut().enumerate() {
                let candidate = *flag;
                if scan == hints::Scan::Sparse && !candidate {
                    continue;
                }
                *flag = !self.matches(surface, index);
                missed += usize::from(*flag && !candidate);
            }
            if scan == hints::Scan::Sparse && !changed.contains(&true) {
                self.compare(surface, changed);
                missed = changed.iter().filter(|&&v| v).count();
            }
        }
        let count = changed.iter().filter(|&&v| v).count();
        if count == 0 {
            return Ok(missed);
        }
        let columns = surface.width as usize / 64;
        let profile = cache.profile;
        // If an encoder fails or unwinds after updating only some bands,
        // the next refresh must rebuild every strip before using this cache.
        self.valid = false;
        let encode = |(band, (slots, rows)): (usize, Band<'_>)| -> Result<(), Error> {
            // Motion can invalidate a whole band. Retain those pixels in
            // screen order instead of scattering sixteen writes per tile.
            let flags = &changed[band * columns..(band + 1) * columns];
            let copied = if let SurfacePixels::Borrowed { row_bytes, bytes } = surface.pixels {
                if !flags.contains(&false) {
                    let pitch = columns * TILE_ROW;
                    let visible = (usize::from(surface.height) - band * 16).min(16);
                    let first = band * 16 * row_bytes;
                    if pitch == row_bytes {
                        rows[..visible * pitch]
                            .copy_from_slice(&bytes[first..first + visible * pitch]);
                    } else {
                        for (y, target) in rows.chunks_exact_mut(pitch).take(visible).enumerate() {
                            let start = first + y * row_bytes;
                            target.copy_from_slice(&bytes[start..start + pitch]);
                        }
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            for (col, slot) in slots.iter_mut().enumerate() {
                if !flags[col] {
                    continue;
                }
                let tile = surface.tile(col * 64, band * 16);
                let old = slot.take().map(|cached| cached.strip);
                let (strip, _) =
                    encode_tile(profile, (col * 64) as u16, (band * 16) as u16, &tile, old)?;
                if !copied {
                    for (row, source) in rows
                        .chunks_exact_mut(columns * TILE_ROW)
                        .zip(tile.as_flattened().chunks_exact(TILE_ROW))
                    {
                        row[col * TILE_ROW..col * TILE_ROW + TILE_ROW].copy_from_slice(source);
                    }
                }
                *slot = Some(CachedStrip {
                    pixels: CachedPixels::Raster,
                    strip,
                });
            }
            Ok(())
        };
        let slots = &mut cache.slots;
        let band_bytes = columns * TILE_BYTES;
        let workers = workers.clamp(1, 8);
        if count < 512 || workers == 1 {
            slots
                .chunks_mut(columns)
                .zip(self.bytes.chunks_mut(band_bytes))
                .enumerate()
                .try_for_each(encode)?;
        } else {
            if cache.workers.as_ref().map(EncodingWorkers::len) != Some(workers) {
                drop(cache.workers.take());
                cache.workers = Some(EncodingWorkers::new(workers)?);
            }
            cache.workers.as_ref().unwrap().run(|| {
                slots
                    .par_chunks_mut(columns)
                    .zip(self.bytes.par_chunks_mut(band_bytes))
                    .enumerate()
                    .try_for_each(encode)
            })?;
        }
        cache.retained = slots.len() * std::mem::size_of::<Option<CachedStrip>>()
            + self.bytes.len()
            + slots.iter().map(cached_size).sum::<usize>();
        debug_assert!(cache.retained <= cache.budget);
        self.valid = true;
        Ok(missed)
    }
}
