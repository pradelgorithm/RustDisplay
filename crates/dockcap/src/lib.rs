//! Multi-display discovery and capture on macOS with an explicit frame-sink boundary.
//!
//! Layering: `geometry`, `sink`, `policy`, `change` and `error` are platform independent.
//! `display` and `capture` wrap CoreGraphics and ScreenCaptureKit and exist only on macOS.

#[cfg(target_os = "macos")]
pub mod capture;
pub mod change;
pub mod diag;
#[cfg(target_os = "macos")]
pub mod display;
pub mod displaylink;
pub mod driver_event;
pub mod error;
mod frame_scheduling;
pub mod geometry;
pub mod layout;
pub mod policy;
pub mod preview;
#[cfg(target_os = "macos")]
pub mod registry;
pub mod schedule;
pub mod sim;
pub mod sink;
pub mod supervisor;
pub mod topology;
#[cfg(target_os = "macos")]
pub mod virtual_display;

/// CoreGraphics display identifier (`CGDirectDisplayID`).
pub type DisplayId = u32;

pub use error::{CaptureError, DisplayError, SinkError};
pub use geometry::{DirtyRegion, Rect};
pub use sink::{FrameMeta, FrameSink, NullSink, PixelFormat, StatsHandle, StatsSink};
pub use topology::{DisplayFilter, DisplayInfo};
