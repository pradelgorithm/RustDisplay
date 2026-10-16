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
    debt: Box<[u8]>,
    invalidated: bool,
}

/// CPU work for one next input, independent of the preceding USB completion.
/// Bytes are retained in the computational cache; no capture-buffer borrow survives.
/// A token can be staged only once and only after the preceding update is acknowledged.
pub struct RefreshedSurface {
    owner: std::sync::Arc<()>,
    revision: u64,
    changed: Vec<bool>,
}

/// A changed strip is carried in three successive logical submissions, as
/// specified by the pinned Ridge delivery policy. This is independent of the
/// keyframe's two presentations and of the trailer's three phases.
pub struct DamageEncoder {
    cache: FrameEncoder,
    budget: usize,
    dimensions: Option<(u16, u16)>,
    enabled: bool,
    initialized: bool,
    debt: Box<[u8]>,
    generation: u64,
    pending: Option<Pending>,
    owner: std::sync::Arc<()>,
    connector: Option<u8>,
    cache_revision: u64,
    unprepared: Option<u64>,
    // Returned only by a matching completed token. It is moved into the next
    // frame builder, so no writable alias of an in-flight payload exists.
    output: Vec<u8>,
}
impl DamageEncoder {
    pub fn new(profile: RidgeProfile, max_cache_bytes: usize) -> Self {
        Self {
            cache: FrameEncoder::new(profile, max_cache_bytes),
            budget: max_cache_bytes,
            dimensions: None,
            enabled: false,
            initialized: false,
            debt: Box::new([]),
            generation: 0,
            pending: None,
            owner: std::sync::Arc::new(()),
            connector: None,
            cache_revision: 0,
            unprepared: None,
            output: Vec::new(),
        }
    }

    fn reset(&mut self, dimensions: (u16, u16)) {
        if self.dimensions == Some(dimensions) {
            return;
        }
        let count = usize::from(dimensions.0).div_ceil(64) * usize::from(dimensions.1).div_ceil(16);
        // Account for worst-case cached pixels/encoded strips, slot metadata,
        // committed debt and one staged debt copy before allocating. Allocator
        // overhead and the separately bounded outgoing frame are not included.
        let per_tile =
            TILE_BYTES + haar::Strip::MAX_BYTES + std::mem::size_of::<Option<CachedStrip>>() + 3;
        self.enabled = count
            .checked_mul(per_tile)
            .is_some_and(|n| n <= self.budget);
        self.debt = if self.enabled {
            vec![0; count].into_boxed_slice()
        } else {
            Box::new([])
        };
        self.output = Vec::new();
        self.cache = FrameEncoder::new(self.cache.profile, self.budget - self.debt.len() * 2);
        self.cache.reset(dimensions);
        self.dimensions = Some(dimensions);
        self.initialized = false;
        self.unprepared = None;
    }

    fn invalidate(&mut self) {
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
        let workers = std::thread::available_parallelism().map_or(1, usize::from);
        match self.cache.refresh(surface, workers) {
            Ok(changed) => {
                self.unprepared = Some(self.cache_revision);
                Ok(Some(RefreshedSurface {
                    owner: std::sync::Arc::clone(&self.owner),
                    revision: self.cache_revision,
                    changed,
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
        let mut staged = if full {
            vec![0; self.debt.len()].into_boxed_slice()
        } else {
            self.debt.clone()
        };
        for (index, changed) in refreshed.changed.into_iter().enumerate() {
            if !full && changed {
                staged[index] = 3;
            }
        }
        let result = self.stage(staged, full, connector, sequence, kind, max_output_bytes);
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
            return self.retain(bytes, true, Box::new([])).map(Some);
        }
        let refreshed = self
            .refresh_input(surface, connector)?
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
        self.stage(
            self.debt.clone(),
            false,
            connector,
            sequence,
            FrameKind::Running,
            max_output_bytes,
        )
    }

    fn stage(
        &mut self,
        mut staged: Box<[u8]>,
        full: bool,
        connector: u8,
        sequence: u32,
        kind: FrameKind,
        max_output_bytes: usize,
    ) -> Result<Option<PreparedUpdate>, Error> {
        if !full && !staged.iter().any(|&n| n != 0) {
            return Ok(None);
        }
        let (width, height) = self.dimensions.ok_or(Error::Surface)?;
        let columns = usize::from(width).div_ceil(64);
        let rows = usize::from(height).div_ceil(16);
        // Expand at the selection owner, including idle replays. Sending only
        // the changed strip leaves sibling strips in the dock's rotating region
        // unspecified, even if their pixels match our last acknowledged input.
        let region_columns = columns.div_ceil(4);
        let mut selected = vec![full; region_columns * rows.div_ceil(4)];
        if !full {
            for (index, &debt) in staged.iter().enumerate() {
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
            .filter(|(i, _)| selected[(i / columns / 4) * region_columns + i % columns / 4])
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
        for debt in &mut staged {
            *debt = debt.saturating_sub(1);
        }
        self.retain(bytes, full, staged).map(Some)
    }

    fn retain(
        &mut self,
        bytes: Vec<u8>,
        keyframe: bool,
        debt: Box<[u8]>,
    ) -> Result<PreparedUpdate, Error> {
        let generation = self.generation.checked_add(1).ok_or(Error::UpdateCounter)?;
        self.generation = generation;
        self.pending = Some(Pending {
            generation,
            debt,
            invalidated: false,
        });
        Ok(PreparedUpdate {
            bytes,
            generation,
            keyframe,
            owner: std::sync::Arc::clone(&self.owner),
        })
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
        self.debt = pending.debt;
        self.initialized = self.enabled && !pending.invalidated;
        if self.enabled {
            self.output = update.bytes;
            self.output.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
