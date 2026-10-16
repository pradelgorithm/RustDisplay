#![cfg(target_os = "macos")]
//! Live tests against real displays. They need an attached display and Screen Recording
//! permission for the process running them, so they are ignored by default:
//!
//! ```text
//! cargo test -p dockcap --test live_capture -- --ignored --nocapture
//! ```

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dockcap::capture::{event_channel, CaptureConfig, CaptureSession, DisplayFilter, MacBackend};
use dockcap::display::list_displays;
use dockcap::error::SinkError;
use dockcap::policy::RestartPolicy;
use dockcap::sink::{FrameMeta, FrameSink, StatsSink};
use dockcap::supervisor::{Supervisor, SupervisorEvent};

#[test]
#[ignore = "needs a display and Screen Recording permission"]
fn supervisor_captures_frames_and_shuts_down_cleanly() {
    let (stats_sink, stats) = StatsSink::new();
    let (events_tx, _events_rx) = event_channel();
    let backend = MacBackend::new(
        DisplayFilter::All,
        CaptureConfig::default(),
        Box::new(move |_| Box::new(stats_sink.clone())),
        events_tx,
    );
    let mut supervisor = Supervisor::new(backend, RestartPolicy::default());
    let start = Instant::now();

    let events = supervisor.reconcile(start.elapsed());
    let failures: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, SupervisorEvent::StartFailed { .. }))
        .collect();
    assert!(
        failures.is_empty(),
        "start failed (is Screen Recording granted?): {failures:?}"
    );
    assert!(
        !supervisor.active_displays().is_empty(),
        "no display was started: {events:?}"
    );

    // The first frame of a stream is always delivered, even when the screen is static.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && stats.snapshot().values().all(|s| s.frames == 0) {
        std::thread::sleep(Duration::from_millis(50));
    }

    let shutdown = supervisor.shutdown();
    assert!(
        shutdown
            .iter()
            .all(|e| matches!(e, SupervisorEvent::Stopped(_))),
        "unexpected shutdown events: {shutdown:?}"
    );
    assert_eq!(supervisor.retained_count(), 0);

    let snap = stats.snapshot();
    assert!(
        snap.values().any(|s| s.frames > 0),
        "no frames delivered: {snap:?}"
    );
    for (id, s) in &snap {
        assert_eq!(
            s.sessions_started, s.sessions_ended,
            "display {id}: begin/end unbalanced: {s:?}"
        );
        assert!(s.bytes > 0 || s.frames == 0);
    }
}

#[derive(Default)]
struct Counts {
    begin: AtomicUsize,
    end: AtomicUsize,
}

struct CountingSink(Arc<Counts>);

impl FrameSink for CountingSink {
    fn begin(&mut self, _: u32) {
        self.0.begin.fetch_add(1, Ordering::SeqCst);
    }
    fn frame(&mut self, _: &FrameMeta, _: &[u8]) -> Result<(), SinkError> {
        Ok(())
    }
    fn end(&mut self, _: u32) {
        self.0.end.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
#[ignore = "needs a display and Screen Recording permission"]
fn dropping_a_running_session_ends_the_sink_exactly_once() {
    let display = list_displays()
        .expect("list displays")
        .into_iter()
        .find(|d| d.is_active && d.mirrors.is_none())
        .expect("an active display");
    let counts = Arc::new(Counts::default());
    let (tx, _rx) = event_channel();

    let session = CaptureSession::start(
        display.id,
        &CaptureConfig::default(),
        Box::new(CountingSink(counts.clone())),
        tx,
    )
    .expect("start capture (is Screen Recording granted?)");
    assert_eq!(counts.begin.load(Ordering::SeqCst), 1);
    assert_eq!(counts.end.load(Ordering::SeqCst), 0);

    drop(session);
    assert_eq!(
        counts.end.load(Ordering::SeqCst),
        1,
        "sink.end must run once on drop"
    );
}
