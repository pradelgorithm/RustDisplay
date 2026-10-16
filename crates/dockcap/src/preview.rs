//! Downscaled preview frames, delivered through the ordinary [`FrameSink`] seam.
//!
//! Proves the seam end to end: capture, then processing in Rust, then something a person can
//! look at. Platform independent; the GUI turns [`Thumb`] into a texture.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::SinkError;
use crate::sink::{FrameMeta, FrameSink, PixelFormat};

/// A small RGBA image (straight alpha, row-major, no padding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumb {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    /// Sequence number of the source frame, so a viewer can tell whether it changed.
    pub sequence: u64,
}

/// Downscales a BGRA frame to at most `max_width` pixels wide, keeping the aspect ratio.
///
/// Each output pixel averages up to a 2x2 sample of its source block, which is fast and avoids
/// the shimmer of single-pixel sampling. Returns `None` for an empty frame, a zero `max_width`,
/// or when the buffer is smaller than `bytes_per_row * height` (never reads out of bounds).
pub fn downscale_bgra(
    pixels: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    max_width: usize,
    sequence: u64,
) -> Option<Thumb> {
    if width == 0 || height == 0 || max_width == 0 || bytes_per_row < width.checked_mul(4)? {
        return None;
    }
    if pixels.len() < bytes_per_row.checked_mul(height)? {
        return None;
    }
    let out_w = width.min(max_width);
    let out_h = ((height as u128 * out_w as u128) / width as u128).max(1) as usize;
    let mut rgba = vec![0u8; out_w * out_h * 4];

    for oy in 0..out_h {
        let y0 = oy * height / out_h;
        let y1 = ((oy + 1) * height / out_h).max(y0 + 1).min(height);
        let ys = [y0, y0 + (y1 - y0 - 1) / 2 + usize::from(y1 - y0 > 1)].map(|y| y.min(height - 1));
        for ox in 0..out_w {
            let x0 = ox * width / out_w;
            let x1 = ((ox + 1) * width / out_w).max(x0 + 1).min(width);
            let xs =
                [x0, x0 + (x1 - x0 - 1) / 2 + usize::from(x1 - x0 > 1)].map(|x| x.min(width - 1));
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for &y in &ys {
                for &x in &xs {
                    let i = y * bytes_per_row + x * 4;
                    b += u32::from(pixels[i]);
                    g += u32::from(pixels[i + 1]);
                    r += u32::from(pixels[i + 2]);
                }
            }
            let o = (oy * out_w + ox) * 4;
            rgba[o] = (r / 4) as u8;
            rgba[o + 1] = (g / 4) as u8;
            rgba[o + 2] = (b / 4) as u8;
            rgba[o + 3] = 255;
        }
    }
    Some(Thumb {
        width: out_w,
        height: out_h,
        rgba,
        sequence,
    })
}

/// Latest preview of one display; cheap to clone, readable from any thread.
#[derive(Debug, Clone, Default)]
pub struct PreviewHandle(Arc<Mutex<Option<Thumb>>>);

impl PreviewHandle {
    /// The latest thumbnail if it differs from `seen_sequence`.
    pub fn take_if_new(&self, seen_sequence: Option<u64>) -> Option<Thumb> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|t| Some(t.sequence) != seen_sequence)
            .cloned()
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// A sink that keeps a throttled, downscaled copy of the latest frame.
pub struct PreviewSink {
    handle: PreviewHandle,
    max_width: usize,
    min_interval: Duration,
    last: Option<Instant>,
}

impl PreviewSink {
    pub fn new(max_width: usize, min_interval: Duration) -> (Self, PreviewHandle) {
        let handle = PreviewHandle::default();
        (
            Self {
                handle: handle.clone(),
                max_width,
                min_interval,
                last: None,
            },
            handle,
        )
    }
}

impl FrameSink for PreviewSink {
    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError> {
        if meta.format != PixelFormat::Bgra8 {
            return Err(SinkError::Rejected(format!(
                "preview needs BGRA, got {:?}",
                meta.format
            )));
        }
        let now = Instant::now();
        if self
            .last
            .is_some_and(|t| now.duration_since(t) < self.min_interval)
        {
            return Ok(());
        }
        let thumb = downscale_bgra(
            pixels,
            meta.width,
            meta.height,
            meta.bytes_per_row,
            self.max_width,
            meta.sequence,
        )
        .ok_or_else(|| SinkError::Rejected("frame has inconsistent dimensions".into()))?;
        self.last = Some(now);
        *self.handle.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(thumb);
        Ok(())
    }

    fn end(&mut self, _display_id: u32) {
        self.handle.clear();
    }
}

/// Delivers every event to several sinks. A sink that fails does not stop the others; the first
/// error is returned after all have seen the frame.
pub struct CompositeSink(pub Vec<Box<dyn FrameSink>>);

impl FrameSink for CompositeSink {
    fn begin(&mut self, display_id: u32) {
        self.0.iter_mut().for_each(|s| s.begin(display_id));
    }

    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError> {
        let mut first_error = None;
        for sink in &mut self.0 {
            if let Err(e) = sink.frame(meta, pixels) {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn end(&mut self, display_id: u32) {
        self.0.iter_mut().for_each(|s| s.end(display_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::DirtyRegion;

    fn bgra(
        width: usize,
        height: usize,
        stride: usize,
        px: impl Fn(usize, usize) -> [u8; 4],
    ) -> Vec<u8> {
        let mut v = vec![0xEE; stride * height]; // padding is poisoned so a stride bug shows
        for y in 0..height {
            for x in 0..width {
                v[y * stride + x * 4..][..4].copy_from_slice(&px(x, y));
            }
        }
        v
    }

    fn meta(w: usize, h: usize, stride: usize, seq: u64) -> FrameMeta {
        FrameMeta {
            display_id: 1,
            sequence: seq,
            width: w,
            height: h,
            bytes_per_row: stride,
            format: PixelFormat::Bgra8,
            presentation_time: None,
            dirty: DirtyRegion::default(),
        }
    }

    #[test]
    fn solid_colour_survives_and_channels_are_swizzled_to_rgba() {
        let src = bgra(64, 36, 64 * 4, |_, _| [10, 20, 30, 255]); // B, G, R
        let t = downscale_bgra(&src, 64, 36, 64 * 4, 16, 7).unwrap();
        assert_eq!((t.width, t.height, t.sequence), (16, 9, 7));
        assert!(t.rgba.chunks(4).all(|p| p == [30, 20, 10, 255]));
    }

    #[test]
    fn row_padding_is_ignored() {
        let stride = 64 * 4 + 32;
        let src = bgra(64, 8, stride, |_, _| [0, 0, 255, 255]);
        let t = downscale_bgra(&src, 64, 8, stride, 8, 0).unwrap();
        assert!(
            t.rgba.chunks(4).all(|p| p == [255, 0, 0, 255]),
            "padding bytes leaked into the image"
        );
    }

    #[test]
    fn halves_stay_on_their_own_side() {
        let src = bgra(100, 10, 400, |x, _| {
            if x < 50 {
                [0, 0, 255, 255]
            } else {
                [255, 0, 0, 255]
            }
        });
        let t = downscale_bgra(&src, 100, 10, 400, 10, 0).unwrap();
        let px = |x: usize| &t.rgba[(x) * 4..(x) * 4 + 3];
        assert_eq!(px(1), [255, 0, 0]); // red from the left half
        assert_eq!(px(8), [0, 0, 255]); // blue from the right half
    }

    #[test]
    fn smaller_than_max_width_is_not_upscaled() {
        let src = bgra(8, 4, 32, |_, _| [1, 2, 3, 255]);
        let t = downscale_bgra(&src, 8, 4, 32, 640, 0).unwrap();
        assert_eq!((t.width, t.height), (8, 4));
    }

    #[test]
    fn extreme_aspect_ratio_keeps_at_least_one_row() {
        let src = bgra(4000, 1, 16_000, |_, _| [9, 9, 9, 255]);
        let t = downscale_bgra(&src, 4000, 1, 16_000, 100, 0).unwrap();
        assert_eq!((t.width, t.height), (100, 1));
    }

    #[test]
    fn rejects_bad_input_instead_of_reading_out_of_bounds() {
        let ok = vec![0u8; 16 * 4];
        assert!(downscale_bgra(&ok, 0, 4, 16, 8, 0).is_none());
        assert!(downscale_bgra(&ok, 4, 4, 16, 0, 0).is_none());
        assert!(
            downscale_bgra(&ok, 4, 4, 8, 8, 0).is_none(),
            "stride smaller than a row"
        );
        assert!(
            downscale_bgra(&ok[..32], 4, 4, 16, 8, 0).is_none(),
            "buffer shorter than the frame"
        );
        assert!(
            downscale_bgra(&ok, usize::MAX, 4, usize::MAX, 8, 0).is_none(),
            "overflowing size"
        );
    }

    #[test]
    fn sink_throttles_and_handle_reports_only_new_frames() {
        let (mut sink, handle) = PreviewSink::new(8, Duration::from_secs(3600));
        let px = bgra(16, 16, 64, |_, _| [1, 2, 3, 255]);
        sink.frame(&meta(16, 16, 64, 0), &px).unwrap();
        sink.frame(&meta(16, 16, 64, 1), &px).unwrap(); // dropped by the throttle
        let first = handle.take_if_new(None).unwrap();
        assert_eq!(first.sequence, 0);
        assert!(
            handle.take_if_new(Some(0)).is_none(),
            "unchanged frame must not be reported again"
        );
        sink.end(1);
        assert!(
            handle.take_if_new(None).is_none(),
            "ending a session clears the preview"
        );
    }

    #[test]
    fn sink_rejects_non_bgra() {
        let (mut sink, _h) = PreviewSink::new(8, Duration::ZERO);
        let mut m = meta(4, 4, 16, 0);
        m.format = PixelFormat::Other(1);
        assert!(sink.frame(&m, &[0; 64]).is_err());
    }

    #[test]
    fn composite_delivers_to_all_and_reports_the_first_error() {
        struct Fail;
        impl FrameSink for Fail {
            fn frame(&mut self, _: &FrameMeta, _: &[u8]) -> Result<(), SinkError> {
                Err(SinkError::Rejected("nope".into()))
            }
        }
        let (stats, h) = crate::sink::StatsSink::new();
        let mut c = CompositeSink(vec![Box::new(Fail), Box::new(stats)]);
        c.begin(1);
        assert!(c.frame(&meta(4, 4, 16, 0), &[0; 64]).is_err());
        c.end(1);
        let s = &h.snapshot()[&1];
        assert_eq!(
            (s.frames, s.sessions_started, s.sessions_ended),
            (1, 1, 1),
            "later sinks still saw the frame"
        );
    }
}
