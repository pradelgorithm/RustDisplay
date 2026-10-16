//! Restart policy for capture streams that stop on their own.
//!
//! macOS can end a stream at any time (display sleep, permission changes, display
//! reconfiguration). The policy retries with exponential backoff and gives up when
//! restarts inside a sliding window exceed a limit, so a persistently failing display
//! does not spin. Time is injected so the policy is deterministic.

use std::collections::VecDeque;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Restarts allowed inside `window` before giving up.
    pub max_restarts: usize,
    pub window: Duration,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            window: Duration::from_secs(60),
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(8),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    RetryAfter(Duration),
    GiveUp { restarts_in_window: usize },
}

/// Remembers recent restarts for one display. Bounded by `max_restarts + 1` entries.
#[derive(Debug, Default)]
pub struct RestartHistory {
    recent: VecDeque<Duration>,
}

impl RestartHistory {
    /// Records a failure at monotonic time `now` and decides what to do next.
    pub fn on_failure(&mut self, policy: &RestartPolicy, now: Duration) -> RestartDecision {
        while self
            .recent
            .front()
            .is_some_and(|&t| now.saturating_sub(t) > policy.window)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= policy.max_restarts {
            return RestartDecision::GiveUp {
                restarts_in_window: self.recent.len(),
            };
        }
        let attempt = self.recent.len() as u32;
        self.recent.push_back(now);
        let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let delay = policy
            .base_delay
            .checked_mul(factor)
            .unwrap_or(policy.max_delay)
            .min(policy.max_delay);
        RestartDecision::RetryAfter(delay)
    }

    /// A healthy stretch of streaming clears the history.
    pub fn on_healthy(&mut self) {
        self.recent.clear();
    }

    pub fn len(&self) -> usize {
        self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> RestartPolicy {
        RestartPolicy {
            max_restarts: 3,
            window: Duration::from_secs(10),
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(350),
        }
    }

    #[test]
    fn backs_off_exponentially_up_to_the_cap() {
        let mut h = RestartHistory::default();
        let d = |ms| RestartDecision::RetryAfter(Duration::from_millis(ms));
        assert_eq!(h.on_failure(&p(), Duration::from_secs(0)), d(100));
        assert_eq!(h.on_failure(&p(), Duration::from_secs(1)), d(200));
        assert_eq!(h.on_failure(&p(), Duration::from_secs(2)), d(350));
    }

    #[test]
    fn gives_up_after_limit_inside_window() {
        let mut h = RestartHistory::default();
        for t in 0..3 {
            assert!(matches!(
                h.on_failure(&p(), Duration::from_secs(t)),
                RestartDecision::RetryAfter(_)
            ));
        }
        assert_eq!(
            h.on_failure(&p(), Duration::from_secs(3)),
            RestartDecision::GiveUp {
                restarts_in_window: 3
            }
        );
        // Giving up must not grow the history.
        assert_eq!(h.len(), 3);
    }

    #[test]
    fn old_failures_age_out_of_the_window() {
        let mut h = RestartHistory::default();
        for t in 0..3 {
            h.on_failure(&p(), Duration::from_secs(t));
        }
        assert!(matches!(
            h.on_failure(&p(), Duration::from_secs(30)),
            RestartDecision::RetryAfter(d) if d == Duration::from_millis(100)
        ));
    }

    #[test]
    fn healthy_clears_history() {
        let mut h = RestartHistory::default();
        h.on_failure(&p(), Duration::ZERO);
        h.on_healthy();
        assert!(h.is_empty());
    }

    #[test]
    fn huge_attempt_counts_do_not_overflow() {
        let policy = RestartPolicy {
            max_restarts: 100,
            window: Duration::from_secs(1000),
            ..p()
        };
        let mut h = RestartHistory::default();
        for t in 0..80 {
            assert!(
                matches!(h.on_failure(&policy, Duration::from_secs(t)), RestartDecision::RetryAfter(d) if d <= policy.max_delay)
            );
        }
    }
}
