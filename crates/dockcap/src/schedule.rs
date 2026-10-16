//! When to re-read the display topology.
//!
//! A dock reconnect produces a burst of CoreGraphics notifications (each display reports
//! several), and the first ones arrive before the displays are usable. Reconciling on every
//! event would start streams against half-configured displays. Instead events are coalesced:
//! reconcile once the burst has been quiet for `quiet`, or after `max_wait` if events never
//! stop. A periodic `resync` covers notifications the OS never sent (for example a display
//! waking from sleep). Time is injected for deterministic tests.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleConfig {
    pub quiet: Duration,
    pub max_wait: Duration,
    pub resync: Duration,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            quiet: Duration::from_millis(600),
            max_wait: Duration::from_secs(5),
            resync: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// A burst of events ended.
    Settled,
    /// Events kept arriving; reconciling anyway so the burst cannot postpone it forever.
    Stalled,
    /// No reconcile happened for `resync`.
    Resync,
}

#[derive(Debug)]
pub struct ReconcileSchedule {
    config: ScheduleConfig,
    first_event: Option<Duration>,
    last_event: Option<Duration>,
    last_reconcile: Duration,
}

impl ReconcileSchedule {
    /// `now` is the starting time; the first resync is due one interval later.
    pub fn new(config: ScheduleConfig, now: Duration) -> Self {
        Self {
            config,
            first_event: None,
            last_event: None,
            last_reconcile: now,
        }
    }

    pub fn note_event(&mut self, now: Duration) {
        self.first_event.get_or_insert(now);
        self.last_event = Some(now);
    }

    pub fn due(&self, now: Duration) -> Option<Reason> {
        if let (Some(first), Some(last)) = (self.first_event, self.last_event) {
            if now.saturating_sub(last) >= self.config.quiet {
                return Some(Reason::Settled);
            }
            if now.saturating_sub(first) >= self.config.max_wait {
                return Some(Reason::Stalled);
            }
        }
        (now.saturating_sub(self.last_reconcile) >= self.config.resync).then_some(Reason::Resync)
    }

    /// Call after reconciling. Clears the pending burst.
    pub fn done(&mut self, now: Duration) {
        self.first_event = None;
        self.last_event = None;
        self.last_reconcile = now;
    }

    pub fn has_pending_events(&self) -> bool {
        self.last_event.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn cfg() -> ScheduleConfig {
        ScheduleConfig {
            quiet: ms(100),
            max_wait: ms(1_000),
            resync: ms(2_000),
        }
    }

    #[test]
    fn a_burst_produces_one_reconcile_after_it_goes_quiet() {
        let mut s = ReconcileSchedule::new(cfg(), ms(0));
        for t in [10, 30, 60, 90] {
            s.note_event(ms(t));
            assert_eq!(s.due(ms(t)), None);
        }
        assert_eq!(
            s.due(ms(150)),
            None,
            "still inside the quiet period of the last event"
        );
        assert_eq!(s.due(ms(190)), Some(Reason::Settled));
        s.done(ms(190));
        assert_eq!(s.due(ms(400)), None, "burst is cleared; nothing pending");
    }

    #[test]
    fn a_never_ending_stream_of_events_still_reconciles() {
        let mut s = ReconcileSchedule::new(cfg(), ms(0));
        let mut t = 0;
        while t < 1_000 {
            s.note_event(ms(t));
            assert_eq!(s.due(ms(t)), None);
            t += 50;
        }
        assert_eq!(s.due(ms(1_000)), Some(Reason::Stalled));
    }

    #[test]
    fn resync_fires_without_any_event() {
        let mut s = ReconcileSchedule::new(cfg(), ms(0));
        assert_eq!(s.due(ms(1_999)), None);
        assert_eq!(s.due(ms(2_000)), Some(Reason::Resync));
        s.done(ms(2_000));
        assert_eq!(s.due(ms(3_999)), None);
        assert_eq!(s.due(ms(4_000)), Some(Reason::Resync));
    }

    #[test]
    fn event_after_done_starts_a_new_burst() {
        let mut s = ReconcileSchedule::new(cfg(), ms(0));
        s.note_event(ms(10));
        s.done(ms(200));
        assert!(!s.has_pending_events());
        s.note_event(ms(250));
        assert!(s.has_pending_events());
        assert_eq!(s.due(ms(350)), Some(Reason::Settled));
    }
}
