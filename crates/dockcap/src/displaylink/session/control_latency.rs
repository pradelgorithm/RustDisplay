//! Bounded success-only timing for periodic control requests. No wire payload,
//! request counter, transport policy or failure interpretation is retained here.
use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(1);
const FRAME_INTERVAL_120HZ: Duration = Duration::from_micros(8333);

#[derive(Clone, Copy)]
pub(super) enum Traffic {
    Status = 0,
    Heartbeat = 1,
}
impl Traffic {
    pub(super) fn for_recipe(word: u16, subtype: u16) -> Option<Self> {
        match (word, subtype) {
            (0x14, 0x0c) => Some(Self::Status),
            (0x16, 0x75) => Some(Self::Heartbeat),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Totals {
    count: u64,
    total: Duration,
    maximum: Duration,
    over_frame_interval: u64,
}
impl Totals {
    fn add(&mut self, elapsed: Duration) {
        self.count = self.count.saturating_add(1);
        self.total = self.total.saturating_add(elapsed);
        self.maximum = self.maximum.max(elapsed);
        self.over_frame_interval = self
            .over_frame_interval
            .saturating_add(u64::from(elapsed >= FRAME_INTERVAL_120HZ));
    }
}

struct Report {
    window: Duration,
    totals: [Totals; 2],
}
impl Report {
    fn emit(&self) {
        use std::io::Write;
        let [status, heartbeat] = self.totals;
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        // Diagnostics cannot replace a successful request with an I/O failure.
        let _ = writeln!(std::io::stderr().lock(),
            "control latency window_ms={:.1} status_count={} status_total_ms={:.3} status_max_ms={:.3} status_over_8_33ms={} heartbeat_count={} heartbeat_total_ms={:.3} heartbeat_max_ms={:.3} heartbeat_over_8_33ms={}; successful paired requests only, includes control send and reply wait",
            ms(self.window), status.count, ms(status.total), ms(status.maximum), status.over_frame_interval,
            heartbeat.count, ms(heartbeat.total), ms(heartbeat.maximum), heartbeat.over_frame_interval);
    }
}

pub(super) struct Stats {
    since: Instant,
    totals: [Totals; 2],
}
impl Stats {
    pub(super) fn new() -> Self {
        Self {
            since: Instant::now(),
            totals: [Totals::default(); 2],
        }
    }

    pub(super) fn success(&mut self, traffic: Traffic, elapsed: Duration) {
        if let Some(report) = self.record_at(traffic, elapsed, Instant::now()) {
            report.emit();
        }
    }

    fn record_at(&mut self, traffic: Traffic, elapsed: Duration, now: Instant) -> Option<Report> {
        self.totals[traffic as usize].add(elapsed);
        let window = now.saturating_duration_since(self.since);
        if window < REPORT_INTERVAL {
            return None;
        }
        let totals = std::mem::take(&mut self.totals);
        self.since = now;
        Some(Report { window, totals })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_request_totals_are_fixed_size_and_reset_after_report() {
        let mut stats = Stats::new();
        let start = stats.since;
        for _ in 0..100_000 {
            assert!(stats
                .record_at(Traffic::Status, Duration::from_micros(1), start)
                .is_none());
        }
        assert!(stats
            .record_at(Traffic::Heartbeat, FRAME_INTERVAL_120HZ, start)
            .is_none());
        let report = stats
            .record_at(
                Traffic::Status,
                Duration::from_millis(12),
                start + REPORT_INTERVAL,
            )
            .unwrap();
        assert_eq!(
            report.totals[0],
            Totals {
                count: 100_001,
                total: Duration::from_millis(112),
                maximum: Duration::from_millis(12),
                over_frame_interval: 1,
            }
        );
        assert_eq!(report.totals[1].count, 1);
        assert_eq!(report.totals[1].over_frame_interval, 1);
        assert_eq!(stats.totals, [Totals::default(); 2]);
        assert!(stats
            .record_at(
                Traffic::Heartbeat,
                Duration::from_millis(2),
                start + REPORT_INTERVAL
            )
            .is_none());
        let report = stats
            .record_at(
                Traffic::Heartbeat,
                Duration::from_millis(3),
                start + REPORT_INTERVAL * 3,
            )
            .unwrap();
        assert_eq!(report.totals[0], Totals::default());
        assert_eq!(report.totals[1].count, 2);
        assert_eq!(report.totals[1].total, Duration::from_millis(5));
        assert_eq!(report.window, REPORT_INTERVAL * 2);
    }

    #[test]
    fn totals_saturate_and_only_periodic_recipes_are_instrumented() {
        let mut totals = Totals {
            count: u64::MAX,
            total: Duration::MAX,
            maximum: Duration::ZERO,
            over_frame_interval: u64::MAX,
        };
        totals.add(FRAME_INTERVAL_120HZ);
        assert_eq!(totals.count, u64::MAX);
        assert_eq!(totals.total, Duration::MAX);
        assert_eq!(totals.over_frame_interval, u64::MAX);
        assert!(matches!(
            Traffic::for_recipe(0x14, 0x0c),
            Some(Traffic::Status)
        ));
        assert!(matches!(
            Traffic::for_recipe(0x16, 0x75),
            Some(Traffic::Heartbeat)
        ));
        assert!(Traffic::for_recipe(0x48, 0x22).is_none());
        assert!(Traffic::for_recipe(0x14, 0x10).is_none());
    }
}
