//! Bind one explicitly selected capture source to one owned dock channel.
//! The retained handle observes failures and retries cancellation cleanup;
//! dropping a capture callback does not lose the USB session's ownership.

use super::{mode::Timing, session::ControlSession, video::BgraSurface};
use crate::{FrameMeta, FrameSink, PixelFormat, SinkError};
use std::{
    fmt::Display,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    Running,
    Stopped,
    Failed,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: State,
    /// Captured logical updates accepted for submission, possibly still queued.
    pub submitted_frames: u64,
    /// Captured logical updates acknowledged by USB (excludes idle replay).
    pub completed_frames: u64,
    pub failure: Option<String>,
}

trait VideoOutput {
    type Error: Display;
    fn start(
        &mut self,
        connector: u8,
        timing: Timing,
        frame: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<(), Self::Error>;
    fn present(
        &mut self,
        connector: u8,
        frame: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<bool, Self::Error>;
    fn stop(&mut self, connector: u8, max_output_bytes: usize) -> Result<(), Self::Error>;
    fn cleanup(&mut self) -> usize;
    fn completed_frames(&self) -> Option<u64> {
        None
    }
    fn maintain(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
impl VideoOutput for ControlSession {
    type Error = super::session::Error;
    fn start(
        &mut self,
        connector: u8,
        timing: Timing,
        surface: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<(), Self::Error> {
        self.start_video(connector, timing, surface, max_output_bytes)
    }
    fn present(
        &mut self,
        connector: u8,
        surface: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<bool, Self::Error> {
        self.present_frame(connector, surface, max_output_bytes)
    }
    fn stop(&mut self, connector: u8, max_output_bytes: usize) -> Result<(), Self::Error> {
        self.stop_video(connector, max_output_bytes)
    }
    fn maintain(&mut self) -> Result<(), Self::Error> {
        ControlSession::maintain(self)
    }
    fn cleanup(&mut self) -> usize {
        self.retry_video_cleanup()
    }
    fn completed_frames(&self) -> Option<u64> {
        Some(self.completed_video_updates())
    }
}

struct Pipeline<S: VideoOutput> {
    output: S,
    source_display_id: u32,
    connector: u8,
    timing: Timing,
    max_output_bytes: usize,
    state: State,
    submitted_frames: u64,
    failure: Option<S::Error>,
}
impl<S: VideoOutput> Pipeline<S> {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.state,
            submitted_frames: self.submitted_frames,
            completed_frames: self
                .output
                .completed_frames()
                .unwrap_or(self.submitted_frames),
            failure: self.failure.as_ref().map(ToString::to_string),
        }
    }
    fn remember<T>(&mut self, result: Result<T, S::Error>) -> Result<T, SinkError> {
        result.map_err(|error| {
            let message = error.to_string();
            self.failure = Some(error);
            self.state = State::Failed;
            SinkError::Rejected(message)
        })
    }
    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError> {
        if matches!(self.state, State::Stopped | State::Failed) {
            return Err(SinkError::Rejected("dock sink is stopped or failed".into()));
        }
        if meta.display_id != self.source_display_id || meta.format != PixelFormat::Bgra8 {
            return Err(SinkError::Rejected(
                "capture source identity or pixel format does not match dock binding".into(),
            ));
        }
        let (width, height) = self.timing.dimensions();
        if (meta.width, meta.height) != (usize::from(width), usize::from(height)) {
            return Err(SinkError::Rejected(
                "capture dimensions differ from selected monitor timing".into(),
            ));
        }
        let surface = BgraSurface::new(width, height, meta.bytes_per_row, pixels)
            .map_err(|e| SinkError::Rejected(e.to_string()))?;
        let result = if self.state == State::Waiting {
            self.output
                .start(self.connector, self.timing, &surface, self.max_output_bytes)
                .map(|()| true)
        } else {
            self.output
                .present(self.connector, &surface, self.max_output_bytes)
        };
        let submitted = self.remember(result)?;
        self.state = State::Running;
        if submitted {
            self.submitted_frames = self.submitted_frames.saturating_add(1);
        }
        Ok(())
    }
    fn maintain(&mut self) -> Result<(), SinkError> {
        if self.state == State::Running {
            let result = self.output.maintain();
            self.remember(result)?;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), SinkError> {
        if self.state == State::Stopped {
            return Ok(());
        }
        if self.state == State::Failed {
            let cause = self
                .failure
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "failure cause unavailable".into());
            return Err(SinkError::Rejected(format!(
                "dock session failed: {cause}; only cancellation cleanup is permitted"
            )));
        }
        if self.state == State::Running {
            let result = self.output.stop(self.connector, self.max_output_bytes);
            self.remember(result)?;
        }
        self.state = State::Stopped;
        Ok(())
    }
}

/// Callback adapter; the matching handle must remain with the capture owner
/// until capture has stopped and shutdown/cleanup has been observed.
pub struct CaptureSink {
    shared: Arc<Mutex<Pipeline<ControlSession>>>,
}
#[derive(Clone)]
pub struct SinkHandle {
    shared: Arc<Mutex<Pipeline<ControlSession>>>,
}

fn poisoned() -> SinkError {
    SinkError::Rejected("dock sink lock is poisoned; session remains owned".into())
}
impl CaptureSink {
    pub fn new(
        session: ControlSession,
        source_display: u32,
        connector: u8,
        timing: Timing,
        max_output_bytes: usize,
    ) -> Result<(Self, SinkHandle), SinkError> {
        if source_display == 0 || connector > 1 || max_output_bytes < 2560 {
            return Err(SinkError::Rejected(
                "invalid dock/capture binding or output max_output_bytes".into(),
            ));
        }
        timing
            .ridge_set_mode_body(connector, 0, &[0; 6])
            .map_err(|e| SinkError::Rejected(e.to_string()))?;
        let shared = Arc::new(Mutex::new(Pipeline {
            output: session,
            source_display_id: source_display,
            connector,
            timing,
            max_output_bytes,
            state: State::Waiting,
            submitted_frames: 0,
            failure: None,
        }));
        Ok((
            Self {
                shared: Arc::clone(&shared),
            },
            SinkHandle { shared },
        ))
    }
}
impl FrameSink for CaptureSink {
    fn frame(&mut self, meta: &FrameMeta, pixels: &[u8]) -> Result<(), SinkError> {
        self.shared
            .lock()
            .map_err(|_| poisoned())?
            .frame(meta, pixels)
    }
    fn end(&mut self, display_id: u32) {
        if let Ok(mut pipeline) = self.shared.lock() {
            if pipeline.source_display_id == display_id {
                let _ = pipeline.close();
            }
        }
    }
}
impl SinkHandle {
    pub fn snapshot(&self) -> Result<Snapshot, SinkError> {
        Ok(self.shared.lock().map_err(|_| poisoned())?.snapshot())
    }
    /// Idempotent after successful close; failures retain the typed error and
    /// owned session. Stop the capture stream before calling from its owner.
    pub fn shutdown(&self) -> Result<(), SinkError> {
        self.shared.lock().map_err(|_| poisoned())?.close()
    }
    /// Call from the owner's run loop so a static desktop still gets status
    /// dialogue. Serialization is shared with frame submission and shutdown.
    pub fn maintain(&self) -> Result<(), SinkError> {
        self.shared.lock().map_err(|_| poisoned())?.maintain()
    }

    pub fn retry_cleanup(&self) -> Result<usize, SinkError> {
        let mut pipeline = self.shared.lock().map_err(|_| poisoned())?;
        if pipeline.state != State::Failed {
            return Ok(0);
        }
        Ok(pipeline.output.cleanup())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::displaylink::mode::Axis;
    #[derive(Default)]
    struct Fake {
        starts: usize,
        frames: usize,
        stops: usize,
        fail_present: bool,
        fail_stop: bool,
        polls: usize,
        fail_poll: bool,
        unchanged: bool,
        completed: Option<u64>,
        queued: u64,
    }
    impl VideoOutput for Fake {
        type Error = &'static str;
        fn start(
            &mut self,
            _: u8,
            _: Timing,
            _: &BgraSurface<'_>,
            _: usize,
        ) -> Result<(), Self::Error> {
            self.starts += 1;
            if self.completed.is_some() {
                self.queued += 1;
            }
            Ok(())
        }
        fn present(&mut self, _: u8, _: &BgraSurface<'_>, _: usize) -> Result<bool, Self::Error> {
            self.frames += 1;
            if self.fail_present {
                Err("partial USB frame")
            } else {
                if !self.unchanged && self.completed.is_some() {
                    self.queued += 1;
                }
                Ok(!self.unchanged)
            }
        }
        fn stop(&mut self, _: u8, _: usize) -> Result<(), Self::Error> {
            self.stops += 1;
            if self.fail_stop {
                Err("sink power-down failed")
            } else {
                Ok(())
            }
        }
        fn maintain(&mut self) -> Result<(), Self::Error> {
            self.polls += 1;
            if self.fail_poll {
                Err("idle control timeout")
            } else {
                if let Some(completed) = self.completed.as_mut() {
                    *completed += self.queued;
                    self.queued = 0;
                }
                Ok(())
            }
        }
        fn cleanup(&mut self) -> usize {
            0
        }
        fn completed_frames(&self) -> Option<u64> {
            self.completed
        }
    }
    fn fixture() -> (Pipeline<Fake>, FrameMeta, Vec<u8>) {
        let h = Axis {
            active: 64,
            blank: 16,
            front_porch: 4,
            sync_width: 4,
        };
        let v = Axis {
            active: 16,
            blank: 4,
            front_porch: 1,
            sync_width: 1,
        };
        let timing = Timing::new(10, h, v, true, true).unwrap();
        (
            Pipeline {
                output: Fake::default(),
                source_display_id: 7,
                connector: 1,
                timing,
                max_output_bytes: 65536,
                state: State::Waiting,
                submitted_frames: 0,
                failure: None,
            },
            FrameMeta {
                display_id: 7,
                sequence: 0,
                width: 64,
                height: 16,
                bytes_per_row: 256,
                format: PixelFormat::Bgra8,
                presentation_time: None,
                dirty: Default::default(),
            },
            vec![0; 64 * 16 * 4],
        )
    }
    #[test]
    fn unchanged_capture_is_not_counted_as_a_usb_submission() {
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.frame(&meta, &pixels).unwrap();
        pipeline.output.unchanged = true;
        pipeline.frame(&meta, &pixels).unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 1);
        assert_eq!(pipeline.snapshot().state, State::Running);
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.output.polls, 1);
    }
    #[test]
    fn rejected_sources_formats_dimensions_and_truncations_never_start_io() {
        let (mut pipeline, meta, pixels) = fixture();
        let mut wrong = meta.clone();
        wrong.display_id = 8;
        assert!(pipeline.frame(&wrong, &pixels).is_err());
        wrong = meta.clone();
        wrong.format = PixelFormat::Other(0);
        assert!(pipeline.frame(&wrong, &pixels).is_err());
        wrong = meta.clone();
        wrong.width = 63;
        assert!(pipeline.frame(&wrong, &pixels).is_err());
        assert!(pipeline.frame(&meta, &pixels[..100]).is_err());
        assert_eq!(pipeline.output.starts, 0);
        pipeline.frame(&meta, &pixels).unwrap();
        pipeline.frame(&meta, &pixels).unwrap();
        assert_eq!(pipeline.output.starts, 1);
        assert_eq!(pipeline.output.frames, 1);
        pipeline.close().unwrap();
        pipeline.close().unwrap();
        assert_eq!(pipeline.output.stops, 1);
        assert!(pipeline.frame(&meta, &pixels).is_err());
    }
    #[test]
    fn idle_maintenance_starts_only_with_live_video_and_retains_failure() {
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.output.polls, 0);
        pipeline.frame(&meta, &pixels).unwrap();
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.output.polls, 1);
        pipeline.output.fail_poll = true;
        assert!(pipeline.maintain().is_err());
        assert_eq!(
            pipeline.snapshot().failure.as_deref(),
            Some("idle control timeout")
        );
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.output.polls, 2);
        assert!(pipeline.frame(&meta, &pixels).is_err());
        assert!(pipeline.close().is_err());
    }

    #[test]
    fn failed_submission_or_shutdown_keeps_session_owned_without_further_writes() {
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.frame(&meta, &pixels).unwrap();
        pipeline.output.fail_present = true;
        assert!(pipeline.frame(&meta, &pixels).is_err());
        assert_eq!(
            pipeline.snapshot().failure.as_deref(),
            Some("partial USB frame")
        );
        assert!(pipeline.frame(&meta, &pixels).is_err());
        let close_error = pipeline.close().unwrap_err().to_string();
        assert!(close_error.contains("partial USB frame"));
        assert_eq!(
            pipeline.snapshot().failure.as_deref(),
            Some("partial USB frame")
        );
        assert_eq!(pipeline.output.frames, 1);
        assert_eq!(pipeline.output.stops, 0);
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.frame(&meta, &pixels).unwrap();
        pipeline.output.fail_stop = true;
        assert!(pipeline.close().is_err());
        assert!(pipeline.close().is_err());
        assert_eq!(pipeline.output.stops, 1);
        assert_eq!(pipeline.snapshot().state, State::Failed);
    }
    #[test]
    fn queued_capture_and_maintenance_ack_have_distinct_frame_counts() {
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.output.completed = Some(0);
        pipeline.frame(&meta, &pixels).unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 1);
        assert_eq!(pipeline.snapshot().completed_frames, 0);
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 1);
        assert_eq!(pipeline.snapshot().completed_frames, 1);
        pipeline.frame(&meta, &pixels).unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 2);
        assert_eq!(pipeline.snapshot().completed_frames, 1);
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 2);
        assert_eq!(pipeline.snapshot().completed_frames, 2);
        pipeline.maintain().unwrap();
        assert_eq!(pipeline.snapshot().completed_frames, 2);
    }
    #[test]
    fn synchronous_output_without_completion_counter_uses_submitted_count() {
        let (mut pipeline, meta, pixels) = fixture();
        pipeline.frame(&meta, &pixels).unwrap();
        assert_eq!(pipeline.snapshot().submitted_frames, 1);
        assert_eq!(pipeline.snapshot().completed_frames, 1);
    }
}
