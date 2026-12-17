//! Transactional changed-strip delivery. Pixel interpretation and encoded
//! strips belong to FrameEncoder; only acknowledged updates advance this ledger.
//! Ridge buffer rotation owns a 4-by-4 strip region (256 by 64 pixels), so
//! selection includes every visible strip in each region containing owed content.
use super::*;

pub struct PreparedUpdate {
    bytes: Vec<u8>,
    generation: u64,
    keyframe: bool,
    owner: std::sync::Arc<()>,
}
impl PreparedUpdate {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
    pub fn is_keyframe(&self) -> bool {
        self.keyframe
    }
}
struct Pending {
    generation: u64,
    invalidated: bool,
}

/// CPU work for one next input, independent of the preceding USB completion.
/// Bytes are retained in the computational cache; no capture-buffer borrow survives.
/// A token can be staged only once and only after the preceding update is acknowledged.
pub struct RefreshedSurface {
    owner: std::sync::Arc<()>,
    revision: u64,
}

/// A changed strip is carried in three successive logical submissions, as
/// specified by the pinned Ridge delivery policy. This is independent of the
/// keyframe's two presentations and of the trailer's three phases.
pub struct DamageEncoder {
    cache: FrameEncoder,
    raster: Option<raster::Raster>,
    budget: usize,
    dimensions: Option<(u16, u16)>,
    enabled: bool,
    initialized: bool,
    debt: Box<[u8]>,
    // Only acknowledge swaps staged into debt. A concurrent refresh owns
    // the changed mask for its revision and never touches either ledger.
    staged: Box<[u8]>,
    changed: Box<[bool]>,
    selected: Box<[bool]>,
    generation: u64,
    pending: Option<Pending>,
    owner: std::sync::Arc<()>,
    connector: Option<u8>,
    cache_revision: u64,
    unprepared: Option<u64>,
    // Returned only by a matching completed token. It is moved into the next
    // frame builder, so no writable alias of an in-flight payload exists.
    output: Vec<u8>,
    small_updates: u8,
    hints: hints::Tracker,
}
// Base this on stable frame geometry, never on the changing dirty count.
// Rebuilding a pool whenever a window moves would undo the wakeup savings.
fn worker_limit(tiles: usize, available: usize) -> usize {
    // 1920x1080 covers 30 columns and 68 bands, including the half band.
    available.clamp(1, if tiles <= 30 * 68 { 3 } else { 8 })
}

impl DamageEncoder {
    pub fn new(profile: RidgeProfile, max_cache_bytes: usize) -> Self {
        Self {
            raster: None,
            cache: FrameEncoder::new(profile, max_cache_bytes),
            budget: max_cache_bytes,
            dimensions: None,
            enabled: false,
            initialized: false,
            debt: Box::new([]),
            staged: Box::new([]),
            changed: Box::new([]),
            selected: Box::new([]),
            generation: 0,
            pending: None,
            owner: std::sync::Arc::new(()),
            connector: None,
            cache_revision: 0,
            unprepared: None,
            output: Vec::new(),
            small_updates: 0,
            hints: hints::Tracker::default(),
        }
    }

    fn reset(&mut self, dimensions: (u16, u16)) {
        if self.dimensions == Some(dimensions) {
            return;
        }
        let columns = usize::from(dimensions.0).div_ceil(64);
        let rows = usize::from(dimensions.1).div_ceil(16);
        let count = columns * rows;
        let regions = columns.div_ceil(4) * rows.div_ceil(4);
        // Two ledgers and a change flag per tile, one flag per 4x4 region.
        // Geometry is u16 and each element occupies one byte.
        let scratch = count * 3 + regions;
        let per_tile =
            TILE_BYTES + haar::Strip::MAX_BYTES + std::mem::size_of::<Option<CachedStrip>>();
        self.enabled = count
            .checked_mul(per_tile)
            .and_then(|size| size.checked_add(scratch))
            .is_some_and(|n| n <= self.budget);
        let tiles = if self.enabled { count } else { 0 };
        self.debt = vec![0; tiles].into_boxed_slice();
        self.staged = vec![0; tiles].into_boxed_slice();
        self.changed = vec![false; tiles].into_boxed_slice();
        self.selected = vec![false; if self.enabled { regions } else { 0 }].into_boxed_slice();
        self.output = Vec::new();
        self.small_updates = 0;
        self.cache = FrameEncoder::new(
            self.cache.profile,
            self.budget - if self.enabled { scratch } else { 0 },
        );
        self.raster = None;
        self.cache.reset(dimensions);
        self.hints.reset();
        self.dimensions = Some(dimensions);
        self.initialized = false;
        self.unprepared = None;
    }

    fn invalidate(&mut self) {
        self.hints.reset();
        self.initialized = false;
        if let Some(pending) = &mut self.pending {
            pending.invalidated = true;
        }
    }

    /// Prepare CPU content while an earlier immutable USB token is outstanding.
    /// A second refresh abandoning a token forces a full update, so no change can
    /// disappear merely because the computational cache already contains it.
    pub fn refresh_input(
        &mut self,
        surface: &BgraSurface<'_>,
        connector: u8,
    ) -> Result<Option<RefreshedSurface>, Error> {
        self.refresh_for_frame(surface, connector, false)
    }

    pub(crate) fn refresh_for_frame(
        &mut self,
        surface: &BgraSurface<'_>,
        connector: u8,
        force_full: bool,
    ) -> Result<Option<RefreshedSurface>, Error> {
        if connector > 1 {
            return Err(Error::Connector);
        }
        if self.connector.is_some_and(|bound| bound != connector) {
            return Err(Error::UpdateIdentity);
        }
        if self.pending.is_some() && self.dimensions != Some(surface.dimensions()) {
            return Err(Error::PendingUpdate);
        }
        self.connector = Some(connector);
        self.reset(surface.dimensions());
        if !self.enabled {
            return Ok(None);
        }
        if self.unprepared.take().is_some() {
            self.invalidate();
        }
        self.cache_revision = self
            .cache_revision
            .checked_add(1)
            .ok_or(Error::UpdateCounter)?;
        let workers = worker_limit(
            self.changed.len(),
            std::thread::available_parallelism().map_or(1, usize::from),
        );
        let scan = self.hints.plan(
            surface.capture,
            self.initialized && !force_full,
            &mut self.changed,
        );
        let raster = self
            .raster
            .get_or_insert_with(|| raster::Raster::admit(surface));
        let refreshed = if raster.active() {
            raster.refresh(&mut self.cache, surface, &mut self.changed, scan, workers)
        } else {
            self.cache
                .refresh_into(surface, workers, &mut self.changed, scan)
        };
        match refreshed {
            Ok(missed) => {
                if scan == hints::Scan::Audit || missed != 0 {
                    self.hints.verified(missed);
                    if missed != 0 {
                        self.invalidate();
                    }
                }
                self.unprepared = Some(self.cache_revision);
                Ok(Some(RefreshedSurface {
                    owner: std::sync::Arc::clone(&self.owner),
                    revision: self.cache_revision,
                }))
            }
            Err(error) => {
                self.invalidate();
                Err(error)
            }
        }
    }

    pub fn prepare_refreshed(
        &mut self,
        refreshed: RefreshedSurface,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        force_full: bool,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        if self.pending.is_some() {
            return Err(Error::PendingUpdate);
        }
        if !std::sync::Arc::ptr_eq(&self.owner, &refreshed.owner)
            || self.unprepared != Some(refreshed.revision)
            || self.connector != Some(connector)
        {
            return Err(Error::UpdateIdentity);
        }
        self.unprepared = None;
        let full = force_full || !self.initialized;
        if !full && !self.changed.contains(&true) && !self.has_replay() {
            self.age_output(0);
            return Ok(None);
        }
        if full {
            self.staged.fill(0);
        } else {
            for ((next, &owed), &dirty) in self.staged.iter_mut().zip(&self.debt).zip(&self.changed)
            {
                *next = if dirty { 3 } else { owed };
            }
        }
        let result = self.stage(full, connector, sequence, kind, max_output_bytes);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    pub fn has_replay(&self) -> bool {
        self.initialized && self.enabled && self.debt.iter().any(|&n| n != 0)
    }

    /// One preparation may be outstanding. Encoding failure invalidates the
    /// computational shadow for delta delivery; the next attempt must be full.
    /// Partial USB failure must poison the transport owner, never acknowledge.
    pub fn prepare(
        &mut self,
        surface: &BgraSurface<'_>,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        force_full: bool,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        if self.pending.is_some() {
            return Err(Error::PendingUpdate);
        }
        if connector > 1 {
            return Err(Error::Connector);
        }
        if self.connector.is_some_and(|bound| bound != connector) {
            return Err(Error::UpdateIdentity);
        }
        // Deltas can fit a budget too small for a keyframe. Only use the
        // lower bound when this call necessarily emits a complete frame.
        if force_full || !self.initialized || self.dimensions != Some(surface.dimensions()) {
            if let Err(problem) = surface.check_full_budget(max_output_bytes) {
                self.unprepared = None;
                self.invalidate();
                return Err(problem);
            }
        }
        self.connector = Some(connector);
        self.reset(surface.dimensions());
        let result = self.prepare_inner(
            surface,
            connector,
            sequence,
            kind,
            force_full,
            max_output_bytes,
        );
        if result.is_err() {
            self.initialized = false;
        }
        result
    }

    fn prepare_inner(
        &mut self,
        surface: &BgraSurface<'_>,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        force_full: bool,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        if !self.enabled {
            let bytes = self
                .cache
                .encode(surface, connector, sequence, kind, max_output_bytes)?;
            return self.retain(bytes, true).map(Some);
        }
        let refreshed = self
            .refresh_for_frame(surface, connector, force_full)?
            .ok_or(Error::Surface)?;
        self.prepare_refreshed(
            refreshed,
            connector,
            sequence,
            kind,
            force_full,
            max_output_bytes,
        )
    }

    /// Repaint owed strips from retained, acknowledged content when capture is
    /// idle. No dirty-rectangle coordinates or borrowed pixel buffers survive.
    pub fn prepare_replay(
        &mut self,
        connector: u8,
        sequence: u32,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        if self.pending.is_some() || self.unprepared.is_some() {
            return Err(Error::PendingUpdate);
        }
        if connector > 1 {
            return Err(Error::Connector);
        }
        if self.connector.is_some_and(|bound| bound != connector) {
            return Err(Error::UpdateIdentity);
        }
        if !self.has_replay() {
            return Ok(None);
        }
        self.staged.copy_from_slice(&self.debt);
        self.stage(
            false,
            connector,
            sequence,
            FrameKind::Running,
            max_output_bytes,
        )
    }

    fn stage(
        &mut self,
        full: bool,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        let (width, _) = self.dimensions.ok_or(Error::Surface)?;
        let columns = usize::from(width).div_ceil(64);
        // Expand at the selection owner, including idle replays. Sending only
        // the changed strip leaves sibling strips in the dock's rotating region
        // unspecified, even if their pixels match our last acknowledged input.
        let region_columns = columns.div_ceil(4);
        let selected = &mut self.selected;
        if !full {
            selected.fill(false);
            for (index, &debt) in self.staged.iter().enumerate() {
                if debt != 0 {
                    selected[(index / columns / 4) * region_columns + index % columns / 4] = true;
                }
            }
        }
        let strips = self
            .cache
            .slots
            .iter()
            .enumerate()
            .filter(|(i, _)| full || selected[(i / columns / 4) * region_columns + i % columns / 4])
            .map(|(_, slot)| {
                slot.as_ref()
                    .map(|entry| &entry.strip)
                    .ok_or(Error::Surface)
            });
        let bytes = encode_strips(
            strips,
            connector,
            sequence,
            kind,
            max_output_bytes,
            std::mem::take(&mut self.output),
        )?;
        for debt in &mut self.staged {
            *debt = debt.saturating_sub(1);
        }
        self.retain(bytes, full).map(Some)
    }

    fn retain(&mut self, bytes: Vec<u8>, keyframe: bool) -> Result<PreparedUpdate, Error> {
        let generation = self.generation.checked_add(1).ok_or(Error::UpdateCounter)?;
        self.generation = generation;
        self.pending = Some(Pending {
            generation,
            invalidated: false,
        });
        Ok(PreparedUpdate {
            bytes,
            generation,
            keyframe,
            owner: std::sync::Arc::clone(&self.owner),
        })
    }

    /// Retire large scratch storage only after sustained low demand. Never
    /// inspect or release the bytes belonging to an outstanding preparation.
    fn age_output(&mut self, used: usize) {
        let capacity = self.output.capacity();
        if capacity > 1024 * 1024 && used < capacity / 4 {
            self.small_updates += 1;
            if self.small_updates == 8 {
                self.output = Vec::new();
                self.small_updates = 0;
            }
        } else {
            self.small_updates = 0;
        }
    }

    /// Consume the exact prepared token only after every presentation's USB
    /// completion succeeded. Rejected identity leaves the preparation owned.
    pub fn acknowledge(&mut self, update: PreparedUpdate) -> Result<(), Error> {
        if !std::sync::Arc::ptr_eq(&self.owner, &update.owner)
            || self.pending.as_ref().map(|p| p.generation) != Some(update.generation)
        {
            return Err(Error::UpdateIdentity);
        }
        let pending = self.pending.take().ok_or(Error::UpdateIdentity)?;
        std::mem::swap(&mut self.debt, &mut self.staged);
        self.initialized = self.enabled && !pending.invalidated;
        if self.enabled {
            self.output = update.bytes;
            self.age_output(self.output.len());
            self.output.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excessive_scratch_retires_only_after_sustained_low_use() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let surface = BgraSurface::solid(64, 16, [3; 4]).unwrap();
        let key = encoder
            .prepare(&surface, 0, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        encoder.acknowledge(key).unwrap();
        encoder.output = Vec::with_capacity(2 * 1024 * 1024);
        for _ in 0..7 {
            assert!(encoder
                .prepare(&surface, 0, 1, FrameKind::Running, false, 65536)
                .unwrap()
                .is_none());
        }
        assert_eq!(encoder.output.capacity(), 2 * 1024 * 1024);
        encoder.age_output(1024 * 1024);
        assert_eq!(encoder.small_updates, 0);
        for _ in 0..8 {
            assert!(encoder
                .prepare(&surface, 0, 1, FrameKind::Running, false, 65536)
                .unwrap()
                .is_none());
        }
        assert_eq!(encoder.output.capacity(), 0);
        assert!(encoder.initialized);
    }

    #[test]
    fn budget_preflight_does_not_block_small_deltas() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 1024 * 1024);
        let mut data = vec![0; 2048 * 16 * 4];
        let surface = BgraSurface::new(2048, 16, 8192, &data).unwrap();
        assert!(matches!(
            encoder.prepare(&surface, 0, 0, FrameKind::Running, false, 512),
            Err(Error::Budget(512))
        ));
        assert!(encoder.dimensions.is_none());
        let key = encoder
            .prepare(&surface, 0, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        encoder.acknowledge(key).unwrap();
        data[0] = 1;
        let changed = BgraSurface::new(2048, 16, 8192, &data).unwrap();
        let delta = encoder
            .prepare(&changed, 0, 1, FrameKind::Running, false, 512)
            .unwrap()
            .unwrap();
        assert!(!delta.is_keyframe());
        assert!(delta.bytes().len() <= 512);
    }

    #[test]
    fn output_reuse_waits_for_ack_and_rechecks_the_next_budget() {
        let pixels: [[u8; 4]; 1024] =
            std::array::from_fn(|i| [(i * 7) as u8, (i * 11) as u8, (i * 19) as u8, 255]);
        let surface = BgraSurface::new(64, 16, 256, pixels.as_flattened()).unwrap();
        let black = BgraSurface::solid(64, 16, [0, 0, 0, 255]).unwrap();
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let first = encoder
            .prepare(&surface, 0, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        let original = first.bytes().to_vec();
        let allocation = first.bytes().as_ptr();
        let refreshed = encoder.refresh_input(&black, 0).unwrap().unwrap();
        assert!(encoder.output.is_empty());
        assert_eq!(encoder.output.capacity(), 0);
        assert_eq!(first.bytes(), original);
        encoder.acknowledge(first).unwrap();
        let second = encoder
            .prepare_refreshed(refreshed, 0, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert_eq!(second.bytes().as_ptr(), allocation);
        assert_eq!(
            second.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &black,
                0,
                1,
                FrameKind::Running,
                65536
            )
            .unwrap()
        );
        encoder.acknowledge(second).unwrap();
        assert!(encoder.output.capacity() > 1);
        assert!(matches!(
            encoder.prepare_replay(0, 2, 1),
            Err(Error::Budget(1))
        ));
        assert_eq!(encoder.output.capacity(), 0);
        assert!(encoder.pending.is_none());
        let recovery = encoder.prepare_replay(0, 2, 65536).unwrap().unwrap();
        assert_eq!(
            recovery.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &black,
                0,
                2,
                FrameKind::Running,
                65536
            )
            .unwrap()
        );
        encoder.acknowledge(recovery).unwrap();
    }
    fn coords(bytes: &[u8]) -> Vec<(u16, u16)> {
        let mut remaining = &bytes[..bytes.len() - 96];
        let mut positions = Vec::new();
        while !remaining.is_empty() {
            let (record, rest) = wire::Envelope::split(remaining).unwrap();
            assert!((remaining.len() - rest.len()) <= 4080);
            let mut body = &record.body()[..record.body().len() - usize::from(record.auxiliary())];
            while !body.is_empty() {
                let length = usize::from(u16::from_le_bytes(body[..2].try_into().unwrap()));
                positions.push((
                    u16::from_le_bytes(body[4..6].try_into().unwrap()),
                    u16::from_le_bytes(body[6..8].try_into().unwrap()),
                ));
                body = &body[2 + length..];
            }
            remaining = rest;
        }
        positions
    }
    #[test]
    fn next_cpu_refresh_before_previous_ack_matches_sequential_delivery() {
        for profile in RidgeProfile::ALL {
            let mut pipelined = DamageEncoder::new(profile, 1024 * 1024);
            let mut sequential = DamageEncoder::new(profile, 1024 * 1024);
            let mut pixels = vec![0; 513 * 65 * 4];
            let initial = BgraSurface::new(513, 65, 513 * 4, &pixels).unwrap();
            for encoder in [&mut pipelined, &mut sequential] {
                let update = encoder
                    .prepare(&initial, 1, 0, FrameKind::Running, false, 1024 * 1024)
                    .unwrap()
                    .unwrap();
                encoder.acknowledge(update).unwrap();
            }
            pixels[0] = 200;
            let first = BgraSurface::new(513, 65, 513 * 4, &pixels).unwrap();
            let pending = pipelined
                .prepare(&first, 1, 1, FrameKind::Running, false, 1024 * 1024)
                .unwrap()
                .unwrap();
            let serial = sequential
                .prepare(&first, 1, 1, FrameKind::Running, false, 1024 * 1024)
                .unwrap()
                .unwrap();
            assert_eq!(pending.bytes(), serial.bytes());
            sequential.acknowledge(serial).unwrap();
            pixels[0] = 0; // revert one pixel while the earlier output is immutable
            pixels[(64 * 513 + 512) * 4] = 111;
            let next = BgraSurface::new(513, 65, 513 * 4, &pixels).unwrap();
            let refreshed = pipelined.refresh_input(&next, 1).unwrap().unwrap();
            assert!(matches!(
                pipelined.prepare_replay(1, 2, 1024 * 1024),
                Err(Error::PendingUpdate)
            ));
            pipelined.acknowledge(pending).unwrap();
            let overlap = pipelined
                .prepare_refreshed(refreshed, 1, 2, FrameKind::Running, false, 1024 * 1024)
                .unwrap()
                .unwrap();
            let serial = sequential
                .prepare(&next, 1, 2, FrameKind::Running, false, 1024 * 1024)
                .unwrap()
                .unwrap();
            assert_eq!(overlap.bytes(), serial.bytes());
            pipelined.acknowledge(overlap).unwrap();
            sequential.acknowledge(serial).unwrap();
            for seq in [3, 4] {
                let overlap = pipelined
                    .prepare_replay(1, seq, 1024 * 1024)
                    .unwrap()
                    .unwrap();
                let serial = sequential
                    .prepare_replay(1, seq, 1024 * 1024)
                    .unwrap()
                    .unwrap();
                assert_eq!(overlap.bytes(), serial.bytes());
                pipelined.acknowledge(overlap).unwrap();
                sequential.acknowledge(serial).unwrap();
            }
            assert!(!pipelined.has_replay());
        }
    }

    #[test]
    fn abandoned_refresh_cannot_hide_changes_or_be_revalidated_by_an_older_ack() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 1024 * 1024);
        let original = BgraSurface::solid(513, 65, [0, 0, 0, 255]).unwrap();
        let pending = encoder
            .prepare(&original, 1, 0, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        let changed = BgraSurface::solid(513, 65, [11, 22, 33, 255]).unwrap();
        let abandoned = encoder.refresh_input(&changed, 1).unwrap().unwrap();
        drop(abandoned);
        let newer = encoder.refresh_input(&changed, 1).unwrap().unwrap();
        encoder.acknowledge(pending).unwrap();
        let full = encoder
            .prepare_refreshed(newer, 1, 1, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert!(full.is_keyframe());
        assert_eq!(
            full.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &changed,
                1,
                1,
                FrameKind::Running,
                1024 * 1024
            )
            .unwrap()
        );
        encoder.acknowledge(full).unwrap();
        let abandoned = encoder.refresh_input(&original, 1).unwrap().unwrap();
        drop(abandoned);
        let recovery = encoder
            .prepare(&original, 1, 2, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert!(recovery.is_keyframe());
    }

    #[test]
    fn outstanding_refresh_identity_geometry_and_budget_errors_remain_explicit() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 1024 * 1024);
        let mut foreign = DamageEncoder::new(RidgeProfile::Balanced, 1024 * 1024);
        let source = BgraSurface::solid(513, 65, [1, 2, 3, 255]).unwrap();
        let pending = encoder
            .prepare(&source, 1, 0, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        let resized = BgraSurface::solid(65, 17, [1, 2, 3, 255]).unwrap();
        assert!(matches!(
            encoder.refresh_input(&resized, 1),
            Err(Error::PendingUpdate)
        ));
        encoder.acknowledge(pending).unwrap();
        let own = encoder.refresh_input(&source, 1).unwrap().unwrap();
        let wrong = foreign.refresh_input(&source, 1).unwrap().unwrap();
        assert!(matches!(
            encoder.prepare_refreshed(wrong, 1, 1, FrameKind::Running, false, 1024 * 1024),
            Err(Error::UpdateIdentity)
        ));
        // A wrong token must not consume the real outstanding CPU preparation.
        assert!(encoder
            .prepare_refreshed(own, 1, 1, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .is_none());
        let next = encoder.refresh_input(&resized, 1).unwrap().unwrap();
        assert!(matches!(
            encoder.prepare_refreshed(next, 1, 2, FrameKind::Running, false, 1),
            Err(Error::Budget(1))
        ));
        let recovery = encoder
            .prepare(&resized, 1, 2, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert!(recovery.is_keyframe());
    }

    #[test]
    fn exact_edge_tiles_replay_for_three_acknowledged_logical_frames_then_idle() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let mut pixels = vec![0; 72 * 4 * 17];
        let surface = BgraSurface::new(65, 17, 72 * 4, &pixels).unwrap();
        let initial = encoder
            .prepare(&surface, 1, 0, FrameKind::Opening, false, 65536)
            .unwrap()
            .unwrap();
        assert!(initial.is_keyframe());
        assert_eq!(
            initial.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &surface,
                1,
                0,
                FrameKind::Opening,
                65536
            )
            .unwrap()
        );
        assert!(matches!(
            encoder.prepare_replay(1, 1, 65536),
            Err(Error::PendingUpdate)
        ));
        encoder.acknowledge(initial).unwrap();
        assert!(matches!(
            encoder.prepare_replay(0, 1, 65536),
            Err(Error::UpdateIdentity)
        ));
        // Changing caller-owned row padding must not select any visible strip.
        pixels[71 * 4] = 123;
        let surface = BgraSurface::new(65, 17, 72 * 4, &pixels).unwrap();
        assert!(encoder
            .prepare(&surface, 1, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .is_none());
        pixels[16 * 72 * 4 + 64 * 4] = 201;
        let surface = BgraSurface::new(65, 17, 72 * 4, &pixels).unwrap();
        let delta = encoder
            .prepare(&surface, 1, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert!(!delta.is_keyframe());
        assert_eq!(coords(delta.bytes()), [(0, 0), (64, 0), (0, 16), (64, 16)]);
        assert!(!encoder.has_replay()); // not acknowledged yet
        encoder.acknowledge(delta).unwrap();
        assert!(encoder.has_replay());
        for sequence in [2, 3] {
            let replay = encoder.prepare_replay(1, sequence, 65536).unwrap().unwrap();
            assert_eq!(coords(replay.bytes()), [(0, 0), (64, 0), (0, 16), (64, 16)]);
            encoder.acknowledge(replay).unwrap();
        }
        assert!(!encoder.has_replay());
        assert!(encoder.prepare_replay(1, 4, 65536).unwrap().is_none());
    }
    #[test]
    fn region_selection_stops_at_256_by_64_boundaries_and_clips_surface_edges() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 1024 * 1024);
        let mut pixels = vec![0; 513 * 65 * 4];
        let surface = BgraSurface::new(513, 65, 513 * 4, &pixels).unwrap();
        let initial = encoder
            .prepare(&surface, 1, 0, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        encoder.acknowledge(initial).unwrap();
        pixels[(63 * 513 + 255) * 4] = 200;
        pixels[(64 * 513 + 512) * 4] = 100;
        let surface = BgraSurface::new(513, 65, 513 * 4, &pixels).unwrap();
        let mut expected: Vec<_> = (0..4)
            .flat_map(|y| (0..4).map(move |x| (x * 64, y * 16)))
            .collect();
        expected.push((512, 64));
        let delta = encoder
            .prepare(&surface, 1, 1, FrameKind::Running, false, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert_eq!(coords(delta.bytes()), expected);
        encoder.acknowledge(delta).unwrap();
        for sequence in [2, 3] {
            let replay = encoder
                .prepare_replay(1, sequence, 1024 * 1024)
                .unwrap()
                .unwrap();
            assert_eq!(coords(replay.bytes()), expected);
            encoder.acknowledge(replay).unwrap();
        }
        assert!(!encoder.has_replay());
    }

    #[test]
    fn newer_content_resets_debt_and_keeps_other_owed_tiles() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let mut pixels = vec![0; 128 * 16 * 4];
        let surface = BgraSurface::new(128, 16, 512, &pixels).unwrap();
        let initial = encoder
            .prepare(&surface, 0, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        encoder.acknowledge(initial).unwrap();
        for (sequence, offset, value, expected) in [
            (1, 0, 200, vec![(0, 0), (64, 0)]),
            (2, 256, 100, vec![(0, 0), (64, 0)]),
            (3, 0, 0, vec![(0, 0), (64, 0)]),
        ] {
            pixels[offset] = value;
            let surface = BgraSurface::new(128, 16, 512, &pixels).unwrap();
            let update = encoder
                .prepare(&surface, 0, sequence, FrameKind::Running, false, 65536)
                .unwrap()
                .unwrap();
            assert_eq!(coords(update.bytes()), expected);
            encoder.acknowledge(update).unwrap();
        }
        assert_eq!(&*encoder.debt, &[2, 1]);
        let replay = encoder.prepare_replay(0, 4, 65536).unwrap().unwrap();
        assert_eq!(coords(replay.bytes()), [(0, 0), (64, 0)]);
        encoder.acknowledge(replay).unwrap();
        let replay = encoder.prepare_replay(0, 5, 65536).unwrap().unwrap();
        assert_eq!(coords(replay.bytes()), [(0, 0), (64, 0)]);
        encoder.acknowledge(replay).unwrap();
        assert!(!encoder.has_replay());
    }
    #[test]
    fn failed_encode_requires_keyframe_and_ack_identity_is_owner_scoped() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let mut other = DamageEncoder::new(RidgeProfile::Balanced, 65536);
        let surface = BgraSurface::solid(128, 32, [12, 34, 56, 255]).unwrap();
        let initial = encoder
            .prepare(&surface, 1, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        let foreign = other
            .prepare(&surface, 0, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert!(matches!(
            encoder.acknowledge(foreign),
            Err(Error::UpdateIdentity)
        ));
        assert!(matches!(
            encoder.prepare(&surface, 1, 1, FrameKind::Running, false, 65536),
            Err(Error::PendingUpdate)
        ));
        encoder.acknowledge(initial).unwrap();
        let changed = BgraSurface::solid(128, 32, [90, 80, 70, 255]).unwrap();
        assert!(matches!(
            encoder.prepare(&changed, 1, 1, FrameKind::Running, false, 1),
            Err(Error::Budget(1))
        ));
        assert!(encoder.prepare_replay(1, 1, 65536).unwrap().is_none());
        let recovery = encoder
            .prepare(&changed, 1, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert!(recovery.is_keyframe());
        assert_eq!(
            recovery.bytes(),
            encode_frame(
                RidgeProfile::Balanced,
                &changed,
                1,
                1,
                FrameKind::Running,
                65536
            )
            .unwrap()
        );
        encoder.acknowledge(recovery).unwrap();
        assert!(!encoder.has_replay());
    }
    #[test]
    fn small_cache_budget_falls_back_to_full_without_omitting_pixels() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 64);
        let surface = BgraSurface::solid(128, 32, [1, 2, 3, 255]).unwrap();
        for sequence in 0..2 {
            let update = encoder
                .prepare(&surface, 1, sequence, FrameKind::Running, false, 65536)
                .unwrap()
                .unwrap();
            assert!(update.is_keyframe());
            assert_eq!(
                update.bytes(),
                encode_frame(
                    RidgeProfile::Balanced,
                    &surface,
                    1,
                    sequence,
                    FrameKind::Running,
                    65536
                )
                .unwrap()
            );
            encoder.acknowledge(update).unwrap();
            assert!(encoder.cache.retained <= 64);
        }
    }

    #[test]
    fn fixed_scratch_is_charged_and_only_rotates_on_acknowledgment() {
        // 5 by 5 tiles, including four partially occupied rotation regions.
        let scratch = 3 * 25 + 4;
        let cache =
            25 * (TILE_BYTES + haar::Strip::MAX_BYTES + std::mem::size_of::<Option<CachedStrip>>());
        let mut small = DamageEncoder::new(RidgeProfile::Balanced, cache + scratch - 1);
        small.reset((257, 65));
        assert!(!small.enabled);
        assert!(
            small.debt.is_empty()
                && small.staged.is_empty()
                && small.changed.is_empty()
                && small.selected.is_empty()
        );
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, cache + scratch);
        encoder.reset((257, 65));
        assert!(encoder.enabled);
        assert_eq!(encoder.cache.budget, cache);
        let ledgers = (encoder.debt.as_ptr(), encoder.staged.as_ptr());
        let masks = (encoder.changed.as_ptr(), encoder.selected.as_ptr());
        let surface = BgraSurface::solid(257, 65, [1; 4]).unwrap();
        let first = encoder
            .prepare(&surface, 0, 0, FrameKind::Opening, false, 65536)
            .unwrap()
            .unwrap();
        let next = BgraSurface::solid(257, 65, [2; 4]).unwrap();
        let token = encoder.refresh_input(&next, 0).unwrap().unwrap();
        assert_eq!((encoder.debt.as_ptr(), encoder.staged.as_ptr()), ledgers);
        encoder.acknowledge(first).unwrap();
        assert_eq!((encoder.staged.as_ptr(), encoder.debt.as_ptr()), ledgers);
        let second = encoder
            .prepare_refreshed(token, 0, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert!(encoder.debt.iter().all(|&v| v == 0));
        encoder.acknowledge(second).unwrap();
        assert!(encoder.debt.iter().all(|&v| v == 2));
        assert!(encoder.prepare_replay(0, 2, 1).is_err());
        assert_eq!((encoder.debt.as_ptr(), encoder.staged.as_ptr()), ledgers);
        assert!(encoder.debt.iter().all(|&v| v == 2));
        assert_eq!((encoder.changed.as_ptr(), encoder.selected.as_ptr()), masks);
    }

    #[test]
    fn default_budget_supports_complete_4k_shadow_and_geometry_change_reprimes_it() {
        let mut encoder = DamageEncoder::new(RidgeProfile::Balanced, 64 * 1024 * 1024);
        encoder.reset((3840, 2160));
        assert!(encoder.enabled);
        assert_eq!(encoder.debt.len(), 8100);
        let first = BgraSurface::solid(128, 16, [50, 60, 70, 255]).unwrap();
        let update = encoder
            .prepare(&first, 1, 0, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        encoder.acknowledge(update).unwrap();
        let resized = BgraSurface::solid(65, 17, [50, 60, 70, 255]).unwrap();
        let update = encoder
            .prepare(&resized, 1, 1, FrameKind::Running, false, 65536)
            .unwrap()
            .unwrap();
        assert!(update.is_keyframe());
        assert_eq!(coords(update.bytes()), [(0, 0), (64, 0), (0, 16), (64, 16)]);
        encoder.acknowledge(update).unwrap();
        assert!(!encoder.has_replay());
    }
}

#[cfg(test)]
mod raster_tests {
    use super::*;
    use crate::{DirtyRegion, FrameMeta, PixelFormat, Rect};
    const BUDGET: usize = 8 * 1024 * 1024;

    #[test]
    fn raster_matches_tiled_bytes_with_padded_rows_hints_misses_and_replays() {
        // A short final group, an unaligned stride and no trailing row padding.
        let (width, height) = (17 * 64, 31 * 16 - 8);
        let stride = width * 4 + 13;
        let len = height * stride - 13;
        for profile in RidgeProfile::ALL {
            let mut data: Vec<u8> = (0..len).map(|i| (i / 5) as u8).collect();
            let mut tiled = DamageEncoder::new(profile, BUDGET);
            tiled.reset((width as u16, height as u16));
            tiled.raster = Some(raster::Raster::default());
            let mut raster = DamageEncoder::new(profile, BUDGET);
            for seq in 0..48u32 {
                // The first periodic audit at 40 must catch the extra change.
                let x = (seq as usize * 71) % (width - 1);
                let y = (seq as usize * 19) % (height - 1);
                data[y * stride + x * 4] ^= 31;
                data[width * 4] ^= 127;
                if seq >= 40 {
                    data[len - 1] ^= 1;
                }
                let meta = FrameMeta {
                    display_id: 3,
                    sequence: u64::from(seq),
                    presentation_time: Some(std::time::Duration::from_millis(u64::from(seq) * 16)),
                    width,
                    height,
                    bytes_per_row: stride,
                    format: PixelFormat::Bgra8,
                    dirty: DirtyRegion::from_rects(
                        [Rect::new(x as f64, y as f64, 1., 1.)],
                        Rect::new(0., 0., width as f64, height as f64),
                        16,
                    ),
                };
                let surface = BgraSurface::from_capture(&meta, &data).unwrap();
                let a = tiled
                    .prepare(&surface, 0, seq, FrameKind::Running, false, BUDGET)
                    .unwrap()
                    .unwrap();
                let b = raster
                    .prepare(&surface, 0, seq, FrameKind::Running, false, BUDGET)
                    .unwrap()
                    .unwrap();
                assert!(raster.raster.as_ref().unwrap().active());
                assert!(raster.cache.retained <= raster.cache.budget);
                assert_eq!(a.bytes(), b.bytes(), "sequence {seq}");
                assert_eq!(b.is_keyframe(), seq == 0 || seq == 40);
                tiled.acknowledge(a).unwrap();
                raster.acknowledge(b).unwrap();
            }
            for seq in 48..50 {
                let a = tiled.prepare_replay(0, seq, BUDGET).unwrap().unwrap();
                let b = raster.prepare_replay(0, seq, BUDGET).unwrap().unwrap();
                assert_eq!(a.bytes(), b.bytes());
                tiled.acknowledge(a).unwrap();
                raster.acknowledge(b).unwrap();
            }
            data[width * 4] ^= 1;
            let padded = BgraSurface::new(width as u16, height as u16, stride, &data).unwrap();
            assert!(raster
                .prepare(&padded, 0, 50, FrameKind::Running, false, BUDGET)
                .unwrap()
                .is_none());
            let flat = BgraSurface::solid(width as u16, height as u16, [5; 4]).unwrap();
            let a = tiled
                .prepare(&flat, 0, 51, FrameKind::Running, false, BUDGET)
                .unwrap()
                .unwrap();
            let b = raster
                .prepare(&flat, 0, 51, FrameKind::Running, false, BUDGET)
                .unwrap()
                .unwrap();
            assert_eq!(a.bytes(), b.bytes());
            raster.acknowledge(b).unwrap();
            raster.reset((65, 17));
            assert!(raster.raster.is_none());
        }
    }

    #[test]
    fn small_frame_pool_respects_available_parallelism_and_keeps_large_frames_wide() {
        assert_eq!(worker_limit(30 * 68, 1), 1);
        assert_eq!(worker_limit(30 * 68, 2), 2);
        assert_eq!(worker_limit(30 * 68, 12), 3);
        assert_eq!(worker_limit(40 * 90, 12), 8);
        assert_eq!(worker_limit(60 * 135, 6), 6);
    }

    #[test]
    fn full_motion_retains_complete_and_short_bands_without_stale_pixels() {
        let (width, height) = (1024, 520);
        let mut bytes: Vec<u8> = (0..width * height * 4).map(|i| (i / 5) as u8).collect();
        for profile in RidgeProfile::ALL {
            let mut cached = DamageEncoder::new(profile, BUDGET);
            let mut reference = DamageEncoder::new(profile, BUDGET);
            reference.reset((width as u16, height as u16));
            reference.raster = Some(raster::Raster::default());
            // The last change at 2 is replayed at 3 and 4 before idle.
            for seq in 0..6 {
                match seq {
                    1 => bytes.iter_mut().for_each(|b| *b = b.wrapping_add(17)),
                    2 => *bytes.last_mut().unwrap() ^= 0x80,
                    _ => {}
                }
                let frame =
                    BgraSurface::new(width as u16, height as u16, width * 4, &bytes).unwrap();
                let a = cached
                    .prepare(&frame, 0, seq, FrameKind::Running, false, BUDGET)
                    .unwrap();
                let b = reference
                    .prepare(&frame, 0, seq, FrameKind::Running, false, BUDGET)
                    .unwrap();
                assert!(cached.raster.as_ref().unwrap().active());
                if seq == 5 {
                    assert!(a.is_none() && b.is_none());
                } else {
                    let (a, b) = (a.unwrap(), b.unwrap());
                    assert_eq!(a.bytes(), b.bytes());
                    cached.acknowledge(a).unwrap();
                    reference.acknowledge(b).unwrap();
                }
            }
        }
    }

    #[test]
    fn raster_admission_keeps_compact_and_partial_inputs_tiled() {
        let bytes = vec![1; 1024 * 512 * 4];
        let flat = BgraSurface::new(1024, 512, 4096, &bytes).unwrap();
        assert!(!raster::Raster::admit(&flat).active());
        let texture: Vec<_> = (0..bytes.len()).map(|i| i as u8).collect();
        for (width, height) in [(1023, 512), (1024, 511), (64, 16)] {
            let input = BgraSurface::new(width, height, 4096, &texture).unwrap();
            assert!(!raster::Raster::admit(&input).active());
        }
        let mut tiny = DamageEncoder::new(RidgeProfile::Balanced, 1024);
        tiny.reset((1024, 512));
        assert!(!tiny.enabled && tiny.raster.is_none());
    }
}
