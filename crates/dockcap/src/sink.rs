//! The boundary between capture and whatever consumes frames.
//!
//! A sink borrows each frame's pixels only for the duration of the call, so a frame's
//! underlying buffer is unlocked as soon as `frame` returns. A sink that needs the bytes
//! later must copy them. The DisplayLink adapter implements this boundary in
//! `displaylink::sink`; live submissions pass, while usable desktop scanout
//! remains under investigation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::SinkError;
use crate::geometry::{DirtyRegion, Rect};

/// Pixel layout of a delivered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 8-bit blue, green, red, alpha (`kCVPixelFormatType_32BGRA`).
    Bgra8,
    /// Any other FourCC; the bytes are delivered unchanged.
    Other(u32),
}

impl PixelFormat {
    pub const BGRA_FOURCC: u32 = u32::from_be_bytes(*b"BGRA");

    pub fn from_fourcc(code: u32) -> Self {
        if code == Self::BGRA_FOURCC {
            Self::Bgra8
        } else {
            Self::Other(code)
        }
    }
}

/// Facts about one delivered frame. Everything here comes from the capture API or is derived
/// from it; `dirty` is empty when the API reported no damage rectangles.
#[derive(Debug, Clone)]
pub struct FrameMeta {
    pub display_id: u32,
    /// Capture callback ordinal. Skipped samples leave gaps.
    pub sequence: u64,
    pub width: usize,
    pub height: usize,
    pub bytes_per_row: usize,
    pub format: PixelFormat,
    pub presentation_time: Option<Duration>,
    pub dirty: DirtyRegion,
}

impl FrameMeta {
    pub fn bounds(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width as f64, self.height as f64)
    }
}

pub trait FrameSink: Send {
    /// Called before the first frame of a capture session for `display_id`.
    fn begin(&mut self, _display_id: u32) {}
    /// Called for each frame. `pixels` holds `bytes_per_row * height` bytes.
    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError>;
    /// Called after the last frame of a capture session, including after an error stop.
    fn end(&mut self, _display_id: u32) {}
}

/// Discards frames. Useful to measure capture cost without a consumer.
#[derive(Debug, Default)]
pub struct NullSink;

impl FrameSink for NullSink {
    fn frame(&mut self, _meta: &FrameMeta, _pixels: &[u8]) -> Result<(), SinkError> {
        Ok(())
    }
}

/// Per-display counters collected by [`StatsSink`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayStats {
    pub frames: u64,
    pub bytes: u64,
    pub frames_without_damage_info: u64,
    pub dirty_coverage_sum: f64,
    pub last_size: Option<(usize, usize)>,
    pub sessions_started: u64,
    pub sessions_ended: u64,
}

impl DisplayStats {
    pub fn mean_dirty_coverage(&self) -> Option<f64> {
        let with_info = self.frames.saturating_sub(self.frames_without_damage_info);
        (with_info > 0).then(|| self.dirty_coverage_sum / with_info as f64)
    }
}

/// Read side of a [`StatsSink`]; cheap to clone and safe to read while capture runs.
#[derive(Debug, Clone, Default)]
pub struct StatsHandle(Arc<Mutex<HashMap<u32, DisplayStats>>>);

impl StatsHandle {
    pub fn snapshot(&self) -> HashMap<u32, DisplayStats> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Counts frames, bytes and damage coverage per display. Clones share the same counters.
#[derive(Debug, Default, Clone)]
pub struct StatsSink {
    shared: StatsHandle,
}

impl StatsSink {
    pub fn new() -> (Self, StatsHandle) {
        let shared = StatsHandle::default();
        (
            Self {
                shared: shared.clone(),
            },
            shared,
        )
    }

    fn with<R>(&self, id: u32, f: impl FnOnce(&mut DisplayStats) -> R) -> R {
        let mut map = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        f(map.entry(id).or_default())
    }
}

impl FrameSink for StatsSink {
    fn begin(&mut self, display_id: u32) {
        self.with(display_id, |s| s.sessions_started += 1);
    }

    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError> {
        let coverage = meta.dirty.coverage(&meta.bounds());
        let has_damage_info = !meta.dirty.is_empty();
        self.with(meta.display_id, |s| {
            s.frames += 1;
            s.bytes += pixels.len() as u64;
            s.last_size = Some((meta.width, meta.height));
            if has_damage_info {
                s.dirty_coverage_sum += coverage;
            } else {
                s.frames_without_damage_info += 1;
            }
        });
        Ok(())
    }

    fn end(&mut self, display_id: u32) {
        self.with(display_id, |s| s.sessions_ended += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: u32, dirty: DirtyRegion) -> FrameMeta {
        FrameMeta {
            display_id: id,
            sequence: 0,
            width: 100,
            height: 100,
            bytes_per_row: 400,
            format: PixelFormat::Bgra8,
            presentation_time: None,
            dirty,
        }
    }

    #[test]
    fn fourcc_maps_bgra_and_preserves_others() {
        assert_eq!(
            PixelFormat::from_fourcc(u32::from_be_bytes(*b"BGRA")),
            PixelFormat::Bgra8
        );
        let other = u32::from_be_bytes(*b"420v");
        assert_eq!(PixelFormat::from_fourcc(other), PixelFormat::Other(other));
    }

    #[test]
    fn stats_separate_no_damage_info_from_zero_coverage() {
        let (mut sink, handle) = StatsSink::new();
        sink.begin(7);
        let half = DirtyRegion::from_rects(
            [Rect::new(0.0, 0.0, 100.0, 50.0)],
            Rect::new(0.0, 0.0, 100.0, 100.0),
            8,
        );
        sink.frame(&meta(7, half), &[0; 40_000]).unwrap();
        sink.frame(&meta(7, DirtyRegion::default()), &[0; 40_000])
            .unwrap();
        sink.end(7);
        let s = &handle.snapshot()[&7];
        assert_eq!(
            (s.frames, s.bytes, s.frames_without_damage_info),
            (2, 80_000, 1)
        );
        assert_eq!((s.sessions_started, s.sessions_ended), (1, 1));
        // The frame with no damage info must not drag the mean toward zero.
        assert!((s.mean_dirty_coverage().unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn stats_are_per_display() {
        let (mut sink, handle) = StatsSink::new();
        sink.frame(&meta(1, DirtyRegion::default()), &[0; 4])
            .unwrap();
        sink.frame(&meta(2, DirtyRegion::default()), &[0; 4])
            .unwrap();
        sink.frame(&meta(2, DirtyRegion::default()), &[0; 4])
            .unwrap();
        let snap = handle.snapshot();
        assert_eq!((snap[&1].frames, snap[&2].frames), (1, 2));
    }
}
