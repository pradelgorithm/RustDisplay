//! Keeps one capture session per eligible display alive.
//!
//! The supervisor is generic over a [`Backend`] so its decisions (which displays to capture,
//! when to restart, when to give up, what to keep owning) are testable without a screen.
//!
//! Ownership rules:
//! * A session that cannot be stopped is moved to `retained`, never dropped; shutdown reports it.
//! * A display that exhausts its restart budget stays given up until it disappears and returns.
//! * A mode (size) change restarts the session, because the stream is configured with a size.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::error::CaptureError;
use crate::policy::{RestartDecision, RestartHistory, RestartPolicy};
use crate::DisplayId;

/// A display that should currently be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: DisplayId,
    pub pixel_size: Option<(usize, usize)>,
}

pub trait Session: Sized {
    fn display(&self) -> DisplayId;
    /// The pixel size the session was started with.
    fn size(&self) -> (usize, usize);
    /// Stops the session, or returns it with the reason it could not be stopped.
    fn stop(self) -> Result<(), (Self, CaptureError)>;
}

pub trait Backend {
    type Session: Session;
    /// Displays that should be captured right now; the backend applies its own filter.
    fn targets(&mut self) -> Result<Vec<Target>, String>;
    fn start(&mut self, target: &Target) -> Result<Self::Session, CaptureError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    Started(DisplayId),
    Stopped(DisplayId),
    StartFailed {
        display: DisplayId,
        error: CaptureError,
    },
    RestartScheduled {
        display: DisplayId,
        after: Duration,
    },
    GaveUp {
        display: DisplayId,
        restarts_in_window: usize,
    },
    /// The session could not be stopped and is retained.
    StopFailedRetained {
        display: DisplayId,
        error: CaptureError,
    },
    TargetsUnavailable(String),
}

impl std::fmt::Display for SupervisorEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Started(d) => write!(f, "display {d}: capture started"),
            Self::Stopped(d) => write!(f, "display {d}: capture stopped"),
            Self::StartFailed { display, error } => {
                write!(f, "display {display}: start failed: {error}")
            }
            Self::RestartScheduled { display, after } => {
                write!(f, "display {display}: restart in {after:?}")
            }
            Self::GaveUp {
                display,
                restarts_in_window,
            } => {
                write!(
                    f,
                    "display {display}: giving up after {restarts_in_window} restarts"
                )
            }
            Self::StopFailedRetained { display, error } => {
                write!(
                    f,
                    "display {display}: stop failed, session retained: {error}"
                )
            }
            Self::TargetsUnavailable(m) => write!(f, "cannot list displays: {m}"),
        }
    }
}

struct Active<S> {
    session: S,
    started_at: Duration,
}

pub struct Supervisor<B: Backend> {
    backend: B,
    policy: RestartPolicy,
    active: HashMap<DisplayId, Active<B::Session>>,
    histories: HashMap<DisplayId, RestartHistory>,
    pending: HashMap<DisplayId, Duration>,
    given_up: HashSet<DisplayId>,
    retained: Vec<B::Session>,
}

impl<B: Backend> Supervisor<B> {
    pub fn new(backend: B, policy: RestartPolicy) -> Self {
        Self {
            backend,
            policy,
            active: HashMap::new(),
            histories: HashMap::new(),
            pending: HashMap::new(),
            given_up: HashSet::new(),
            retained: Vec::new(),
        }
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn given_up_displays(&self) -> Vec<DisplayId> {
        let mut ids: Vec<_> = self.given_up.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn active_displays(&self) -> Vec<DisplayId> {
        let mut ids: Vec<_> = self.active.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn retained_count(&self) -> usize {
        self.retained.len()
    }

    pub fn is_given_up(&self, id: DisplayId) -> bool {
        self.given_up.contains(&id)
    }

    pub fn session(&self, id: DisplayId) -> Option<&B::Session> {
        self.active.get(&id).map(|a| &a.session)
    }

    /// Brings the active set in line with the backend's current targets.
    pub fn reconcile(&mut self, now: Duration) -> Vec<SupervisorEvent> {
        let mut events = Vec::new();
        let targets = match self.backend.targets() {
            Ok(t) => t,
            Err(message) => return vec![SupervisorEvent::TargetsUnavailable(message)],
        };
        let wanted: HashSet<DisplayId> = targets.iter().map(|t| t.id).collect();

        // A display that left is forgotten, so a later return starts with a fresh budget.
        self.given_up.retain(|id| wanted.contains(id));
        self.pending.retain(|id, _| wanted.contains(id));
        self.histories
            .retain(|id, _| wanted.contains(id) || self.active.contains_key(id));

        let stale: Vec<DisplayId> = self
            .active
            .iter()
            .filter(|(id, a)| {
                let target = targets.iter().find(|t| t.id == **id);
                match target {
                    None => true,
                    Some(t) => t.pixel_size.is_some_and(|size| size != a.session.size()),
                }
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.stop_active(id, &mut events);
        }

        for target in &targets {
            if self.active.contains_key(&target.id)
                || self.pending.contains_key(&target.id)
                || self.given_up.contains(&target.id)
            {
                continue;
            }
            self.try_start(target, now, &mut events);
        }
        events
    }

    /// The stream for `display` ended without being asked to. Applies the restart policy.
    pub fn on_stream_stopped(&mut self, display: DisplayId, now: Duration) -> Vec<SupervisorEvent> {
        let mut events = Vec::new();
        // The system already ended the stream; dropping the session finishes its sink.
        if self.active.remove(&display).is_some() {
            events.push(SupervisorEvent::Stopped(display));
        }
        self.schedule_restart(display, now, &mut events);
        events
    }

    /// Starts restarts whose delay has elapsed and marks long-healthy sessions healthy.
    pub fn tick(&mut self, now: Duration) -> Vec<SupervisorEvent> {
        let mut events = Vec::new();
        for (id, a) in &self.active {
            if now.saturating_sub(a.started_at) >= self.policy.window {
                if let Some(h) = self.histories.get_mut(id) {
                    h.on_healthy();
                }
            }
        }
        let due: Vec<DisplayId> = self
            .pending
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| *id)
            .collect();
        if due.is_empty() {
            return events;
        }
        let targets = match self.backend.targets() {
            Ok(t) => t,
            Err(message) => return vec![SupervisorEvent::TargetsUnavailable(message)],
        };
        for id in due {
            self.pending.remove(&id);
            // A display that left while waiting has nothing to restart.
            if let Some(target) = targets.iter().find(|t| t.id == id) {
                self.try_start(target, now, &mut events);
            }
        }
        events
    }

    /// Stops everything. Sessions that fail to stop are retained and reported.
    pub fn shutdown(&mut self) -> Vec<SupervisorEvent> {
        let mut events = Vec::new();
        self.pending.clear();
        let ids: Vec<DisplayId> = self.active.keys().copied().collect();
        for id in ids {
            self.stop_active(id, &mut events);
        }
        // One more attempt at sessions retained earlier.
        let earlier = std::mem::take(&mut self.retained);
        for session in earlier {
            let id = session.display();
            match session.stop() {
                Ok(()) => events.push(SupervisorEvent::Stopped(id)),
                Err((session, error)) => {
                    events.push(SupervisorEvent::StopFailedRetained { display: id, error });
                    self.retained.push(session);
                }
            }
        }
        events
    }

    fn try_start(&mut self, target: &Target, now: Duration, events: &mut Vec<SupervisorEvent>) {
        match self.backend.start(target) {
            Ok(session) => {
                self.active.insert(
                    target.id,
                    Active {
                        session,
                        started_at: now,
                    },
                );
                events.push(SupervisorEvent::Started(target.id));
            }
            Err(error) => {
                events.push(SupervisorEvent::StartFailed {
                    display: target.id,
                    error,
                });
                self.schedule_restart(target.id, now, events);
            }
        }
    }

    fn schedule_restart(
        &mut self,
        display: DisplayId,
        now: Duration,
        events: &mut Vec<SupervisorEvent>,
    ) {
        let history = self.histories.entry(display).or_default();
        match history.on_failure(&self.policy, now) {
            RestartDecision::RetryAfter(after) => {
                self.pending.insert(display, now + after);
                events.push(SupervisorEvent::RestartScheduled { display, after });
            }
            RestartDecision::GiveUp { restarts_in_window } => {
                self.given_up.insert(display);
                events.push(SupervisorEvent::GaveUp {
                    display,
                    restarts_in_window,
                });
            }
        }
    }

    fn stop_active(&mut self, id: DisplayId, events: &mut Vec<SupervisorEvent>) {
        let Some(active) = self.active.remove(&id) else {
            return;
        };
        match active.session.stop() {
            Ok(()) => events.push(SupervisorEvent::Stopped(id)),
            Err((session, error)) => {
                events.push(SupervisorEvent::StopFailedRetained { display: id, error });
                self.retained.push(session);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct World {
        targets: Vec<Target>,
        start_results: Vec<Result<(), CaptureError>>,
        stop_fails: HashSet<DisplayId>,
        started: Vec<DisplayId>,
        stopped: Vec<DisplayId>,
    }

    struct FakeSession {
        id: DisplayId,
        size: (usize, usize),
        world: Rc<RefCell<World>>,
    }

    impl Session for FakeSession {
        fn display(&self) -> DisplayId {
            self.id
        }
        fn size(&self) -> (usize, usize) {
            self.size
        }
        fn stop(self) -> Result<(), (Self, CaptureError)> {
            if self.world.borrow().stop_fails.contains(&self.id) {
                return Err((self, CaptureError::StopTimeout(Duration::from_secs(1))));
            }
            self.world.borrow_mut().stopped.push(self.id);
            Ok(())
        }
    }

    struct FakeBackend(Rc<RefCell<World>>);

    impl Backend for FakeBackend {
        type Session = FakeSession;
        fn targets(&mut self) -> Result<Vec<Target>, String> {
            Ok(self.0.borrow().targets.clone())
        }
        fn start(&mut self, t: &Target) -> Result<FakeSession, CaptureError> {
            let mut w = self.0.borrow_mut();
            let result = if w.start_results.is_empty() {
                Ok(())
            } else {
                w.start_results.remove(0)
            };
            result?;
            w.started.push(t.id);
            Ok(FakeSession {
                id: t.id,
                size: t.pixel_size.unwrap_or((1, 1)),
                world: self.0.clone(),
            })
        }
    }

    fn target(id: DisplayId, w: usize, h: usize) -> Target {
        Target {
            id,
            pixel_size: Some((w, h)),
        }
    }

    fn setup(targets: Vec<Target>) -> (Supervisor<FakeBackend>, Rc<RefCell<World>>) {
        let world = Rc::new(RefCell::new(World {
            targets,
            ..World::default()
        }));
        let policy = RestartPolicy {
            max_restarts: 2,
            window: Duration::from_secs(10),
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(1),
        };
        (Supervisor::new(FakeBackend(world.clone()), policy), world)
    }

    const T0: Duration = Duration::ZERO;

    #[test]
    fn starts_every_target_once_and_is_idempotent() {
        let (mut s, w) = setup(vec![
            target(1, 10, 10),
            target(2, 20, 20),
            target(3, 30, 30),
        ]);
        s.reconcile(T0);
        s.reconcile(T0);
        assert_eq!(s.active_displays(), vec![1, 2, 3]);
        assert_eq!(w.borrow().started.len(), 3);
    }

    #[test]
    fn removed_display_is_stopped() {
        let (mut s, w) = setup(vec![target(1, 10, 10), target(2, 20, 20)]);
        s.reconcile(T0);
        w.borrow_mut().targets = vec![target(1, 10, 10)];
        let events = s.reconcile(T0);
        assert_eq!(s.active_displays(), vec![1]);
        assert!(events.contains(&SupervisorEvent::Stopped(2)));
    }

    #[test]
    fn mode_change_restarts_with_new_size() {
        let (mut s, w) = setup(vec![target(1, 10, 10)]);
        s.reconcile(T0);
        w.borrow_mut().targets = vec![target(1, 40, 40)];
        s.reconcile(T0);
        assert_eq!(s.session(1).unwrap().size(), (40, 40));
        assert_eq!(w.borrow().started, vec![1, 1]);
        assert_eq!(w.borrow().stopped, vec![1]);
    }

    #[test]
    fn unknown_size_does_not_force_a_restart() {
        let (mut s, w) = setup(vec![target(1, 10, 10)]);
        s.reconcile(T0);
        w.borrow_mut().targets = vec![Target {
            id: 1,
            pixel_size: None,
        }];
        s.reconcile(T0);
        assert_eq!(w.borrow().started, vec![1]);
    }

    #[test]
    fn stream_stop_restarts_after_backoff() {
        let (mut s, w) = setup(vec![target(1, 10, 10)]);
        s.reconcile(T0);
        let ev = s.on_stream_stopped(1, Duration::from_secs(1));
        assert!(ev.contains(&SupervisorEvent::RestartScheduled {
            display: 1,
            after: Duration::from_millis(100)
        }));
        assert!(s.active_displays().is_empty());
        // Not due yet.
        assert!(s.tick(Duration::from_millis(1_050)).is_empty());
        let ev = s.tick(Duration::from_millis(1_100));
        assert_eq!(ev, vec![SupervisorEvent::Started(1)]);
        assert_eq!(w.borrow().started, vec![1, 1]);
    }

    #[test]
    fn repeated_failures_give_up_and_stay_given_up() {
        // Policy allows two restarts inside the window, so the third failure gives up.
        let (mut s, w) = setup(vec![target(1, 10, 10)]);
        s.reconcile(T0);

        let mut now = Duration::from_secs(1);
        let ev = s.on_stream_stopped(1, now);
        assert!(ev.contains(&SupervisorEvent::RestartScheduled {
            display: 1,
            after: Duration::from_millis(100)
        }));
        now += Duration::from_millis(200);
        assert_eq!(s.tick(now), vec![SupervisorEvent::Started(1)]);

        let ev = s.on_stream_stopped(1, now);
        assert!(ev.contains(&SupervisorEvent::RestartScheduled {
            display: 1,
            after: Duration::from_millis(200)
        }));
        now += Duration::from_millis(500);
        assert_eq!(s.tick(now), vec![SupervisorEvent::Started(1)]);

        let ev = s.on_stream_stopped(1, now);
        assert!(
            ev.contains(&SupervisorEvent::GaveUp {
                display: 1,
                restarts_in_window: 2
            }),
            "{ev:?}"
        );
        assert!(s.is_given_up(1));
        assert!(s.active_displays().is_empty());

        // A given-up display is not restarted by later reconciles or ticks.
        now += Duration::from_secs(1);
        assert!(s.reconcile(now).is_empty());
        assert!(s.tick(now).is_empty());

        // Leaving and returning clears the verdict and the budget.
        w.borrow_mut().targets.clear();
        s.reconcile(now);
        assert!(!s.is_given_up(1));
        w.borrow_mut().targets = vec![target(1, 10, 10)];
        assert_eq!(s.reconcile(now), vec![SupervisorEvent::Started(1)]);
    }

    #[test]
    fn start_failure_is_retried_not_dropped() {
        let (mut s, w) = setup(vec![target(1, 10, 10)]);
        w.borrow_mut().start_results = vec![Err(CaptureError::Start("boom".into()))];
        let ev = s.reconcile(T0);
        assert!(matches!(
            ev[0],
            SupervisorEvent::StartFailed { display: 1, .. }
        ));
        assert!(ev
            .iter()
            .any(|e| matches!(e, SupervisorEvent::RestartScheduled { display: 1, .. })));
        assert!(s.active_displays().is_empty());
        assert_eq!(
            s.tick(Duration::from_secs(1)),
            vec![SupervisorEvent::Started(1)]
        );
    }

    #[test]
    fn failed_stop_is_retained_and_reported_at_shutdown() {
        let (mut s, w) = setup(vec![target(1, 10, 10), target(2, 20, 20)]);
        s.reconcile(T0);
        w.borrow_mut().stop_fails.insert(2);
        let ev = s.shutdown();
        assert!(ev.contains(&SupervisorEvent::Stopped(1)));
        assert!(ev
            .iter()
            .any(|e| matches!(e, SupervisorEvent::StopFailedRetained { display: 2, .. })));
        assert_eq!(s.retained_count(), 1);
        // The stuck session is retried on the next shutdown and released once it stops.
        w.borrow_mut().stop_fails.clear();
        s.shutdown();
        assert_eq!(s.retained_count(), 0);
        assert!(w.borrow().stopped.contains(&2));
    }

    #[test]
    fn healthy_stretch_resets_the_budget() {
        let (mut s, _w) = setup(vec![target(1, 10, 10)]);
        s.reconcile(T0);
        s.on_stream_stopped(1, Duration::from_secs(1));
        s.tick(Duration::from_secs(2)); // restarted at t=2
        s.tick(Duration::from_secs(13)); // healthy for longer than the window
        s.on_stream_stopped(1, Duration::from_secs(14));
        s.tick(Duration::from_secs(15));
        s.on_stream_stopped(1, Duration::from_secs(16));
        // Without the reset this would be the third failure and give up; one more is allowed.
        assert!(!s.is_given_up(1));
    }

    #[test]
    fn targets_error_is_reported_and_state_is_kept() {
        struct Broken;
        impl Backend for Broken {
            type Session = FakeSession;
            fn targets(&mut self) -> Result<Vec<Target>, String> {
                Err("cg down".into())
            }
            fn start(&mut self, _: &Target) -> Result<FakeSession, CaptureError> {
                unreachable!()
            }
        }
        let mut s = Supervisor::new(Broken, RestartPolicy::default());
        assert_eq!(
            s.reconcile(T0),
            vec![SupervisorEvent::TargetsUnavailable("cg down".into())]
        );
    }
}
