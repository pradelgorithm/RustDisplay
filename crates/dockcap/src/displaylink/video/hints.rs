//! Pixel damage is a comparison hint only. Never skip delivery debt or
//! infer a device acknowledgment from capture metadata.
use crate::FrameMeta;
use std::time::Duration;

const INITIAL_AUDITS: u8 = 8;
const AUDIT_INTERVAL: u8 = 32;
const MAX_GAP: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scan {
    Full,
    Audit,
    Sparse,
}

#[derive(Default)]
pub(super) struct Tracker {
    last: Option<(u32, u64, Duration)>,
    verified: u8,
    since_audit: u8,
    disabled: bool,
    full: u64,
    audited: u64,
    sparse: u64,
    candidate_skips: u64,
}

impl Tracker {
    pub(super) fn reset(&mut self) {
        self.last = None;
        self.verified = 0;
        self.since_audit = 0;
        // A failed comparison stays disabled for this encoder's lifetime.
    }

    pub(super) fn plan(
        &mut self,
        meta: Option<&FrameMeta>,
        allowed: bool,
        mask: &mut [bool],
    ) -> Scan {
        let Some(meta) = meta else {
            self.reset();
            return Scan::Full;
        };
        let (scan, candidates) = self.select(meta, allowed, mask);
        match scan {
            Scan::Full => self.full += 1,
            Scan::Audit => self.audited += 1,
            Scan::Sparse => {
                self.sparse += 1;
                self.candidate_skips += (mask.len() - candidates) as u64;
            }
        }
        let total = self.full + self.audited + self.sparse;
        if total % 600 == 0 || (scan == Scan::Sparse && self.sparse == 1) {
            eprintln!(
                "capture damage full={} audited={} sparse={} candidate_skips={} disabled={}",
                self.full, self.audited, self.sparse, self.candidate_skips, self.disabled
            );
        }
        scan
    }

    fn select(&mut self, meta: &FrameMeta, allowed: bool, mask: &mut [bool]) -> (Scan, usize) {
        let previous = self.last.take();
        let Some(time) = meta.presentation_time else {
            self.reset();
            return (Scan::Full, 0);
        };
        self.last = Some((meta.display_id, meta.sequence, time));
        let continuous = previous.is_some_and(|(id, seq, pts)| {
            id == meta.display_id
                && seq.checked_add(1) == Some(meta.sequence)
                && time > pts
                && time - pts <= MAX_GAP
        });
        if self.disabled || !allowed || !continuous {
            self.verified = 0;
            self.since_audit = 0;
            return (Scan::Full, 0);
        }
        let Some(count) = candidates(meta, mask) else {
            // Inspect the next sparse frame after an unknown or dense frame.
            self.since_audit = AUDIT_INTERVAL - 1;
            return (Scan::Full, 0);
        };
        if self.verified < INITIAL_AUDITS || self.since_audit >= AUDIT_INTERVAL - 1 {
            self.since_audit = 0;
            (Scan::Audit, count)
        } else {
            self.since_audit += 1;
            (Scan::Sparse, count)
        }
    }

    pub(super) fn verified(&mut self, missed: usize) {
        if missed != 0 {
            self.disabled = true;
            eprintln!("capture damage missed {missed} changed tiles, disabling hints and sending a keyframe");
        } else {
            self.verified = self.verified.saturating_add(1);
        }
    }
}

// Borrow the existing change mask before the exact comparisons overwrite
// it. Overlapping and fractional rectangles are safe, including the last
// partial tile. An empty/absent list never proves that pixels are unchanged.
fn candidates(meta: &FrameMeta, mask: &mut [bool]) -> Option<usize> {
    let rects = meta.dirty.rects();
    if rects.is_empty() || rects.len() > 16 {
        return None;
    }
    let columns = meta.width.div_ceil(64);
    let rows = meta.height.div_ceil(16);
    if columns.checked_mul(rows)? != mask.len() {
        return None;
    }
    mask.fill(false);
    for r in rects {
        if !r.is_valid()
            || r.x < 0.0
            || r.y < 0.0
            || r.right() > meta.width as f64
            || r.bottom() > meta.height as f64
            || r.right() <= r.x
            || r.bottom() <= r.y
        {
            return None;
        }
        let left = r.x as usize / 64;
        let right = (r.right().ceil() as usize).div_ceil(64);
        let top = r.y as usize / 16;
        let bottom = (r.bottom().ceil() as usize).div_ceil(16);
        if (right - left) * (bottom - top) > mask.len() / 2 {
            return None;
        }
        for y in top..bottom {
            let start = y * columns;
            mask[start + left..start + right].fill(true);
        }
    }
    let count = mask.iter().filter(|&&v| v).count();
    (count != 0 && count <= mask.len() / 2).then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DirtyRegion, PixelFormat, Rect};

    fn frame(seq: u64) -> FrameMeta {
        let bounds = Rect::new(0., 0., 513., 65.);
        FrameMeta {
            display_id: 7,
            sequence: seq,
            width: 513,
            height: 65,
            bytes_per_row: 513 * 4 + 12,
            format: PixelFormat::Bgra8,
            presentation_time: Some(Duration::from_millis(seq * 16)),
            dirty: DirtyRegion::from_rects([Rect::new(1., 1., 1., 1.)], bounds, 16),
        }
    }

    #[test]
    fn outward_rounding_crosses_both_boundaries_and_includes_last_partial_tile() {
        let mut meta = frame(1);
        let bounds = meta.bounds();
        meta.dirty = DirtyRegion::from_rects(
            [
                Rect::new(63.8, 15.8, 0.4, 0.4),
                Rect::new(512., 64., 1., 1.),
                Rect::new(51., 9., 3., 3.),
            ],
            bounds,
            16,
        );
        let mut mask = [true; 45];
        assert_eq!(candidates(&meta, &mut mask), Some(5));
        let indices: Vec<_> = mask
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| v.then_some(i))
            .collect();
        assert_eq!(indices, [0, 1, 9, 10, 44]);
        meta.dirty = DirtyRegion::full(bounds);
        assert_eq!(candidates(&meta, &mut mask), None);
        meta.dirty = DirtyRegion::default();
        assert_eq!(candidates(&meta, &mut mask), None);
    }

    #[test]
    fn gaps_identity_bad_timestamps_and_force_full_break_trust() {
        for case in 0..7 {
            let mut tracker = Tracker::default();
            let mut mask = [false; 45];
            for seq in 0..10 {
                let scan = tracker.plan(Some(&frame(seq)), true, &mut mask);
                if seq == 0 {
                    assert_eq!(scan, Scan::Full);
                } else if seq <= 8 {
                    assert_eq!(scan, Scan::Audit);
                    tracker.verified(0);
                } else {
                    assert_eq!(scan, Scan::Sparse);
                }
            }
            let mut bad = frame(10);
            match case {
                0 => bad.sequence += 1,
                1 => bad.display_id += 1,
                2 => bad.presentation_time = None,
                3 => bad.presentation_time = Some(Duration::ZERO),
                4 => bad.presentation_time = Some(Duration::from_millis(144)),
                5 => bad.presentation_time = Some(Duration::from_secs(2)),
                _ => {}
            }
            assert_eq!(tracker.plan(Some(&bad), case != 6, &mut mask), Scan::Full);
            assert_eq!(tracker.verified, 0);
        }
    }

    #[test]
    fn full_and_sparse_encoders_agree_on_every_update_and_idle_replay() {
        use super::super::{BgraSurface, DamageEncoder, FrameKind, RidgeProfile};
        for profile in RidgeProfile::ALL {
            let budget = 2 * 1024 * 1024;
            let mut exact = DamageEncoder::new(profile, budget);
            let mut hinted = DamageEncoder::new(profile, budget);
            let mut pixels = vec![0; frame(0).bytes_per_row * 65];
            for seq in 0..110u32 {
                let mut meta = frame(u64::from(seq));
                let x = (seq as usize * 71) % meta.width;
                let y = (seq as usize * 11) % meta.height;
                let offset = y * meta.bytes_per_row + x * 4;
                pixels[offset..offset + 4].copy_from_slice(&[seq as u8, 85, 170, 255]);
                meta.dirty = DirtyRegion::from_rects(
                    [Rect::new(x as f64, y as f64, 1., 1.)],
                    meta.bounds(),
                    16,
                );
                if seq == 18 {
                    meta.dirty = DirtyRegion::default();
                }
                if seq == 50 {
                    meta.dirty = DirtyRegion::full(meta.bounds());
                }
                let plain = BgraSurface::new(513, 65, meta.bytes_per_row, &pixels).unwrap();
                let capture = BgraSurface::from_capture(&meta, &pixels).unwrap();
                let a = exact
                    .prepare(&plain, 0, seq, FrameKind::Running, seq == 64, budget)
                    .unwrap()
                    .unwrap();
                let b = hinted
                    .prepare(&capture, 0, seq, FrameKind::Running, seq == 64, budget)
                    .unwrap()
                    .unwrap();
                assert_eq!(a.bytes(), b.bytes(), "seq={seq}");
                exact.acknowledge(a).unwrap();
                hinted.acknowledge(b).unwrap();
            }
            for seq in 110..112 {
                let a = exact.prepare_replay(0, seq, budget).unwrap().unwrap();
                let b = hinted.prepare_replay(0, seq, budget).unwrap().unwrap();
                assert_eq!(a.bytes(), b.bytes());
                exact.acknowledge(a).unwrap();
                hinted.acknowledge(b).unwrap();
            }
            assert!(!hinted.has_replay());
        }
    }

    #[test]
    fn a_nonempty_hint_with_no_matching_change_is_checked_before_idle() {
        use super::super::{encode_frame, BgraSurface, DamageEncoder, FrameKind, RidgeProfile};
        let profile = RidgeProfile::Balanced;
        let budget = 1024 * 1024;
        let mut encoder = DamageEncoder::new(profile, budget);
        let mut pixels = vec![0; frame(0).bytes_per_row * 65];
        for seq in 0..=10 {
            let meta = frame(seq);
            if seq < 9 {
                pixels[meta.bytes_per_row + 4] = seq as u8;
            } else {
                pixels[64 * meta.bytes_per_row + 512 * 4] = seq as u8;
            }
            let surface = BgraSurface::from_capture(&meta, &pixels).unwrap();
            let update = encoder
                .prepare(&surface, 0, seq as u32, FrameKind::Running, false, budget)
                .unwrap()
                .unwrap();
            assert_eq!(update.is_keyframe(), seq == 0 || seq == 9);
            if seq == 9 {
                assert_eq!(
                    update.bytes(),
                    encode_frame(profile, &surface, 0, 9, FrameKind::Running, budget).unwrap()
                );
            }
            encoder.acknowledge(update).unwrap();
        }
    }

    #[test]
    fn periodic_audit_rejects_a_bad_report_and_reprimes_the_complete_frame() {
        use super::super::{encode_frame, BgraSurface, DamageEncoder, FrameKind, RidgeProfile};
        let profile = RidgeProfile::Balanced;
        let budget = 1024 * 1024;
        let mut encoder = DamageEncoder::new(profile, budget);
        let mut pixels = vec![0; frame(0).bytes_per_row * 65];
        for seq in 0..=55 {
            let meta = frame(seq);
            pixels[meta.bytes_per_row + 4] = seq as u8;
            // Sequence 40 is the first periodic audit. Omit the bottom
            // right pixel from this and all subsequent reports.
            if seq >= 40 {
                pixels[64 * meta.bytes_per_row + 512 * 4] = seq as u8;
            }
            let surface = BgraSurface::from_capture(&meta, &pixels).unwrap();
            let update = encoder
                .prepare(&surface, 0, seq as u32, FrameKind::Running, false, budget)
                .unwrap()
                .unwrap();
            assert_eq!(update.is_keyframe(), seq == 0 || seq == 40);
            if seq == 40 {
                assert_eq!(
                    update.bytes(),
                    encode_frame(profile, &surface, 0, 40, FrameKind::Running, budget).unwrap()
                );
            }
            encoder.acknowledge(update).unwrap();
        }
    }
}
