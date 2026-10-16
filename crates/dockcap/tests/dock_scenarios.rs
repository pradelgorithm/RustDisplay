//! Dock edge cases replayed through the real supervisor and reconcile schedule, against a
//! simulated set of displays and a fake clock. No hardware or permissions are needed.
//!
//! Each test names the situation it models. Display ids are chosen the way a dock reconnect
//! changes them: new numbers for the same monitors.

use std::time::Duration;

use dockcap::policy::RestartPolicy;
use dockcap::schedule::{ReconcileSchedule, ScheduleConfig};
use dockcap::sim::{builtin, external, SimBackend, SimHandle};
use dockcap::supervisor::{Supervisor, SupervisorEvent};
use dockcap::topology::{diff, identity_keys, DisplayFilter, TopologyChange};
use dockcap::DisplayInfo;

struct Rig {
    world: SimHandle,
    sup: Supervisor<SimBackend>,
    sched: ReconcileSchedule,
    now: Duration,
    reconciles: usize,
    events: Vec<SupervisorEvent>,
}

impl Rig {
    fn new(displays: Vec<DisplayInfo>, filter: DisplayFilter) -> Self {
        let world = SimHandle::new(displays);
        let policy = RestartPolicy {
            max_restarts: 4,
            window: Duration::from_secs(30),
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(4),
        };
        let mut rig = Self {
            sup: Supervisor::new(SimBackend::new(world.clone(), filter), policy),
            sched: ReconcileSchedule::new(ScheduleConfig::default(), Duration::ZERO),
            world,
            now: Duration::ZERO,
            reconciles: 0,
            events: Vec::new(),
        };
        rig.reconcile_now();
        rig
    }

    fn reconcile_now(&mut self) {
        self.reconciles += 1;
        let ev = self.sup.reconcile(self.now);
        self.events.extend(ev);
        self.sched.done(self.now);
    }

    /// A CoreGraphics notification arrived.
    fn event(&mut self) {
        self.sched.note_event(self.now);
    }

    /// Advances the clock in 50 ms steps, reconciling when the schedule says so.
    fn run(&mut self, millis: u64) {
        let end = self.now + Duration::from_millis(millis);
        while self.now < end {
            self.now += Duration::from_millis(50);
            if self.sched.due(self.now).is_some() {
                self.reconcile_now();
            }
            let ev = self.sup.tick(self.now);
            self.events.extend(ev);
        }
    }

    fn set_displays(&self, displays: Vec<DisplayInfo>) {
        self.world.with(|w| w.displays = displays);
    }
}

fn ids(v: &[u32]) -> Vec<u32> {
    v.to_vec()
}

#[test]
fn hdmi_plus_usbc_both_outputs_are_captured_and_the_panel_is_not() {
    let rig = Rig::new(
        vec![
            builtin(1),
            external(10, Some("HDMI-OUT")),
            external(11, Some("USBC-OUT")),
        ],
        DisplayFilter::External,
    );
    assert_eq!(rig.world.live(), ids(&[10, 11]));
}

#[test]
fn two_usbc_outputs_with_identical_monitors_get_separate_sessions() {
    // Same model, no serial, no UUID: only the unit number tells them apart.
    let a = external(10, None);
    let b = external(11, None);
    assert_ne!(a.identity(), b.identity());
    let rig = Rig::new(vec![a, b], DisplayFilter::External);
    assert_eq!(rig.world.live(), ids(&[10, 11]));
}

#[test]
fn identical_monitors_with_every_identity_field_equal_still_get_two_sessions() {
    let mut a = external(10, None);
    let mut b = external(11, None);
    a.unit = 0;
    b.unit = 0;
    let keys = identity_keys(&[a.clone(), b.clone()]);
    assert_ne!(keys[0], keys[1]);
    let rig = Rig::new(vec![a, b], DisplayFilter::External);
    assert_eq!(rig.world.live(), ids(&[10, 11]));
}

#[test]
fn dock_replug_with_new_ids_leaves_no_old_session_and_one_session_per_new_id() {
    let mut rig = Rig::new(
        vec![external(10, Some("U1")), external(11, Some("U2"))],
        DisplayFilter::External,
    );
    let before = rig.world.with(|w| w.displays.clone());

    // Unplug: both displays vanish at once.
    rig.set_displays(vec![]);
    rig.event();
    rig.run(1_000);
    assert!(rig.world.live().is_empty(), "stale sessions after unplug");

    // Replug: the same monitors come back under different ids.
    rig.set_displays(vec![external(20, Some("U1")), external(21, Some("U2"))]);
    rig.event();
    rig.run(1_000);
    assert_eq!(rig.world.live(), ids(&[20, 21]));
    assert_eq!(
        rig.world.with(|w| w.starts_of(10) + w.starts_of(11)),
        2,
        "old ids are never restarted"
    );

    let after = rig.world.with(|w| w.displays.clone());
    let changes = diff(&before, &after);
    assert!(changes.contains(&TopologyChange::IdChanged {
        identity: "uuid:U1".into(),
        old: 10,
        new: 20
    }));
}

#[test]
fn replug_without_a_gap_swaps_ids_in_one_reconcile() {
    let mut rig = Rig::new(vec![external(10, Some("U1"))], DisplayFilter::External);
    rig.set_displays(vec![external(30, Some("U1"))]);
    rig.event();
    rig.run(1_000);
    assert_eq!(rig.world.live(), ids(&[30]));
}

#[test]
fn a_hotplug_storm_causes_one_reconcile_and_no_premature_start() {
    let mut rig = Rig::new(vec![], DisplayFilter::External);
    let baseline = rig.reconciles;
    // A dock reconnect: dozens of notifications across ~900 ms while displays are half-configured.
    rig.set_displays(vec![external(20, Some("U1")), external(21, Some("U2"))]);
    for _ in 0..30 {
        rig.event();
        rig.run(30); // advances in 50 ms steps, i.e. one step per notification
    }
    assert_eq!(
        rig.reconciles, baseline,
        "must not reconcile while events are still arriving"
    );
    assert!(rig.world.live().is_empty());
    rig.run(1_000);
    assert_eq!(rig.reconciles, baseline + 1);
    assert_eq!(rig.world.live(), ids(&[20, 21]));
}

#[test]
fn display_that_is_not_ready_yet_is_retried_with_backoff_until_it_starts() {
    let mut rig = Rig::new(vec![], DisplayFilter::External);
    rig.world.with(|w| w.start_failures.insert(20, 2));
    rig.set_displays(vec![external(20, Some("U1"))]);
    rig.event();
    rig.run(5_000);
    assert_eq!(rig.world.live(), ids(&[20]));
    let failures = rig
        .events
        .iter()
        .filter(|e| matches!(e, SupervisorEvent::StartFailed { .. }))
        .count();
    let scheduled = rig
        .events
        .iter()
        .filter(|e| matches!(e, SupervisorEvent::RestartScheduled { .. }))
        .count();
    assert_eq!((failures, scheduled), (2, 2));
}

#[test]
fn a_display_that_never_becomes_ready_stops_being_retried() {
    let mut rig = Rig::new(vec![], DisplayFilter::External);
    rig.world.with(|w| w.start_failures.insert(20, usize::MAX));
    rig.set_displays(vec![external(20, Some("U1"))]);
    rig.event();
    rig.run(60_000);
    assert!(rig.sup.is_given_up(20));
    assert!(rig.world.live().is_empty());
    // Bounded: the budget is 4 restarts, so at most 5 attempts in total.
    let attempts = rig
        .events
        .iter()
        .filter(|e| matches!(e, SupervisorEvent::StartFailed { .. }))
        .count();
    assert!(attempts <= 5, "unbounded retries: {attempts}");
}

#[test]
fn a_mirrored_pair_captures_only_the_source() {
    let mut mirror = external(21, Some("U2"));
    mirror.mirrors = Some(20);
    let rig = Rig::new(
        vec![external(20, Some("U1")), mirror],
        DisplayFilter::External,
    );
    assert_eq!(rig.world.live(), ids(&[20]));
}

#[test]
fn unmirroring_starts_the_second_display() {
    let mut mirror = external(21, Some("U2"));
    mirror.mirrors = Some(20);
    let mut rig = Rig::new(
        vec![external(20, Some("U1")), mirror],
        DisplayFilter::External,
    );
    rig.set_displays(vec![external(20, Some("U1")), external(21, Some("U2"))]);
    rig.event();
    rig.run(1_000);
    assert_eq!(rig.world.live(), ids(&[20, 21]));
    assert_eq!(
        rig.world.with(|w| w.starts_of(20)),
        1,
        "the source must not be restarted"
    );
}

#[test]
fn waking_from_sleep_without_any_event_is_caught_by_the_periodic_resync() {
    let mut asleep = external(20, Some("U1"));
    asleep.is_asleep = true;
    let mut rig = Rig::new(vec![asleep], DisplayFilter::External);
    assert!(rig.world.live().is_empty());
    // macOS never sent a notification: the display just woke.
    rig.set_displays(vec![external(20, Some("U1"))]);
    rig.run(6_000);
    assert_eq!(rig.world.live(), ids(&[20]));
}

#[test]
fn mode_change_restarts_only_that_display_with_the_new_size() {
    let mut rig = Rig::new(
        vec![external(20, Some("U1")), external(21, Some("U2"))],
        DisplayFilter::External,
    );
    let mut changed = external(21, Some("U2"));
    changed.pixel_size = Some((1920, 1080));
    rig.set_displays(vec![external(20, Some("U1")), changed]);
    rig.event();
    rig.run(1_000);
    assert_eq!(
        rig.world.with(|w| (w.starts_of(20), w.starts_of(21))),
        (1, 2)
    );
    assert_eq!(rig.sup.session(21).unwrap().size_for_test(), (1920, 1080));
}

#[test]
fn closing_the_lid_stops_the_panel_session_and_leaves_externals_alone() {
    let mut rig = Rig::new(
        vec![builtin(1), external(20, Some("U1"))],
        DisplayFilter::All,
    );
    assert_eq!(rig.world.live(), ids(&[1, 20]));
    rig.set_displays(vec![external(20, Some("U1"))]);
    rig.event();
    rig.run(1_000);
    assert_eq!(rig.world.live(), ids(&[20]));
    assert_eq!(rig.world.with(|w| w.starts_of(20)), 1);
}

#[test]
fn a_session_that_refuses_to_stop_is_retained_not_leaked_or_dropped() {
    let mut rig = Rig::new(vec![external(20, Some("U1"))], DisplayFilter::External);
    rig.world.with(|w| w.stop_fails.insert(20));
    rig.set_displays(vec![]);
    rig.event();
    rig.run(1_000);
    assert_eq!(rig.sup.retained_count(), 1);
    assert_eq!(
        rig.world.live(),
        ids(&[20]),
        "the stream may still be running, so it is still owned"
    );

    rig.world.with(|w| w.stop_fails.clear());
    let ev = rig.sup.shutdown();
    assert!(ev.contains(&SupervisorEvent::Stopped(20)));
    assert_eq!(rig.sup.retained_count(), 0);
    assert!(rig.world.live().is_empty());
}

#[test]
fn shutdown_with_three_outputs_releases_every_session() {
    let mut rig = Rig::new(
        vec![
            external(10, Some("A")),
            external(11, Some("B")),
            external(12, Some("C")),
        ],
        DisplayFilter::External,
    );
    assert_eq!(rig.world.live().len(), 3);
    rig.sup.shutdown();
    assert!(rig.world.live().is_empty());
    let started = rig
        .world
        .with(|w| w.log.iter().filter(|l| l.starts_with("start")).count());
    assert_eq!(started, 3);
}
