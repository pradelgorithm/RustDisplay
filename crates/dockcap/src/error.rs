use std::time::Duration;

/// Failure reported by a [`crate::FrameSink`]. The capture layer counts these and keeps streaming.
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("sink rejected the frame: {0}")]
    Rejected(String),
    #[error("sink I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Failure to discover displays or to observe display changes.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DisplayError {
    #[error("CoreGraphics call {call} failed with code {code}")]
    CoreGraphics { call: &'static str, code: i32 },
}

/// Failure in the capture lifecycle. Variants name the stage so callers can decide whether to retry.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum CaptureError {
    #[error("invalid capture configuration: {0}")]
    InvalidConfiguration(String),
    #[error("screen recording permission is not granted or the content query failed: {0}")]
    ContentQuery(String),
    #[error("display {0} is not available for capture")]
    DisplayNotFound(u32),
    #[error("could not attach the frame receiver: {0}")]
    AttachOutput(String),
    #[error("stream start failed: {0}")]
    Start(String),
    #[error("stream start did not complete within {0:?}")]
    StartTimeout(Duration),
    #[error("stream stop failed: {0}")]
    Stop(String),
    #[error("stream stop did not complete within {0:?}")]
    StopTimeout(Duration),
}
