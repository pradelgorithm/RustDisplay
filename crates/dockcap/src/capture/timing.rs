//! Fixed-size observations at the capture-to-sink boundary. Source timestamps
//! and wall-clock arrivals are different clocks; never subtract one from the other.

use std::time::{Duration, Instant};

#[derive(Debug, Default, Clone, Copy)]
pub struct Intervals {
    pub samples: u64,
    pub total: Duration,
    pub maximum: Duration,
}
impl Intervals {
    fn record(&mut self, duration: Duration) {
        self.samples = self.samples.saturating_add(1);
        self.total = self.total.saturating_add(duration);
        self.maximum = self.maximum.max(duration);
    }
    pub fn mean_ms(&self) -> Option<f64> {
        (self.samples != 0).then(|| self.total.as_secs_f64() * 1000.0 / self.samples as f64)
    }
}

/// One consumed reporting window. Gaps include idle time; these observations
/// neither establish source video cadence nor measure physical panel scanout.
#[derive(Debug, Default, Clone, Copy)]
pub struct TimingSnapshot {
    pub frames: u64,
    pub missing_timestamps: u64,
    pub nonmonotonic_timestamps: u64,
    pub source_gaps: Intervals,
    pub arrival_gaps: Intervals,
    pub lock_wait: Intervals,
    pub sink_work: Intervals,
}

#[derive(Default)]
pub(super) struct Tracker {
    previous_arrival: Option<Instant>,
    previous_source: Option<Duration>,
    window: TimingSnapshot,
}
impl Tracker {
    pub(super) fn record(
        &mut self,
        arrived: Instant,
        source: Option<Duration>,
        lock_wait: Duration,
        sink_work: Duration,
    ) {
        self.window.frames = self.window.frames.saturating_add(1);
        if let Some(previous) = self.previous_arrival.replace(arrived) {
            self.window
                .arrival_gaps
                .record(arrived.saturating_duration_since(previous));
        }
        // A missing timestamp breaks continuity. Do not invent a long interval
        // across an unobserved source sample or turn a regression into zero.
        let previous_source = std::mem::replace(&mut self.previous_source, source);
        match (previous_source, source) {
            (_, None) => {
                self.window.missing_timestamps = self.window.missing_timestamps.saturating_add(1)
            }
            (Some(previous), Some(current)) if current <= previous => {
                self.window.nonmonotonic_timestamps =
                    self.window.nonmonotonic_timestamps.saturating_add(1);
            }
            (Some(previous), Some(current)) => self.window.source_gaps.record(current - previous),
            (None, Some(_)) => {}
        }
        self.window.lock_wait.record(lock_wait);
        self.window.sink_work.record(sink_work);
    }
    pub(super) fn take(&mut self) -> TimingSnapshot {
        // Keep the two anchors so a reporting boundary cannot hide a long gap.
        std::mem::take(&mut self.window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_preserve_clock_continuity_without_retaining_samples() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        for index in 0..300 {
            tracker.record(
                start + Duration::from_millis(index * 20),
                Some(Duration::from_millis(index * 16)),
                Duration::from_millis(2),
                Duration::from_millis(7),
            );
        }
        let first = tracker.take();
        assert_eq!(first.frames, 300);
        assert_eq!(first.source_gaps.samples, 299);
        assert_eq!(first.source_gaps.mean_ms(), Some(16.0));
        assert_eq!(first.arrival_gaps.mean_ms(), Some(20.0));
        assert_eq!(first.lock_wait.mean_ms(), Some(2.0));
        assert_eq!(first.sink_work.maximum, Duration::from_millis(7));
        tracker.record(
            start + Duration::from_millis(6100),
            Some(Duration::from_millis(5000)),
            Duration::ZERO,
            Duration::ZERO,
        );
        let next = tracker.take();
        assert_eq!(next.frames, 1);
        assert_eq!(next.arrival_gaps.maximum, Duration::from_millis(120));
        assert_eq!(next.source_gaps.maximum, Duration::from_millis(216));
        assert_eq!(tracker.take().source_gaps.mean_ms(), None);
    }
    #[test]
    fn unknown_or_regressing_source_time_is_explicit_and_recovers() {
        let mut tracker = Tracker::default();
        for source in [Some(10), None, Some(100), Some(90), Some(90), Some(110)] {
            tracker.record(
                Instant::now(),
                source.map(Duration::from_millis),
                Duration::ZERO,
                Duration::ZERO,
            );
        }
        let report = tracker.take();
        assert_eq!(report.missing_timestamps, 1);
        assert_eq!(report.nonmonotonic_timestamps, 2);
        assert_eq!(report.source_gaps.samples, 1);
        assert_eq!(report.source_gaps.maximum, Duration::from_millis(20));
    }
}
