//! Background thread that owns the supervisor and capture sessions.
//!
//! ScreenCaptureKit start and stop calls block while waiting for the system, so they never run
//! on the UI thread. The UI only reads [`Shared`], a snapshot this thread keeps current.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dockcap::capture::{event_channel, CaptureConfig, MacBackend, StreamEvent};
use dockcap::diag::{
    analyze, Finding, Snapshot, UsbDevice, UsbcPort, DISPLAYLINK_VENDOR_ID, USB_CLASS_BILLBOARD,
};
use dockcap::display::{list_displays, DisplayMonitor};
use dockcap::policy::RestartPolicy;
use dockcap::preview::{CompositeSink, PreviewHandle, PreviewSink};
use dockcap::schedule::{ReconcileSchedule, ScheduleConfig};
use dockcap::sim::{self, SimBackend, SimHandle};
use dockcap::sink::{DisplayStats, FrameMeta, FrameSink, PixelFormat, StatsHandle, StatsSink};
use dockcap::supervisor::{Backend, Supervisor, SupervisorEvent};
use dockcap::topology::{DisplayFilter, DisplayInfo};
use dockcap::{CaptureError, DirtyRegion, DisplayId};

const LOG_LIMIT: usize = 300;
const PREVIEW_WIDTH: usize = 720;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(66);

/// Everything the UI draws. Replaced piecewise by the worker; the UI clones what it needs.
#[derive(Default)]
pub struct Shared {
    pub displays: Vec<DisplayInfo>,
    pub active: Vec<DisplayId>,
    pub given_up: Vec<DisplayId>,
    pub retained: usize,
    pub fps: HashMap<DisplayId, f64>,
    pub stats: HashMap<DisplayId, DisplayStats>,
    pub previews: HashMap<DisplayId, PreviewHandle>,
    pub findings: Vec<Finding>,
    pub log: VecDeque<String>,
    pub capturing: bool,
    pub all_displays: bool,
    pub permission_problem: bool,
    pub demo: bool,
}

pub enum Command {
    SetCapturing(bool),
    SetAllDisplays(bool),
    RefreshDiagnostics,
}

pub struct Worker {
    pub shared: Arc<Mutex<Shared>>,
    pub commands: Sender<Command>,
}

pub fn spawn(ctx: eframe::egui::Context, demo: bool) -> Worker {
    let shared = Arc::new(Mutex::new(Shared {
        demo,
        ..Shared::default()
    }));
    let (tx, rx) = mpsc::channel();
    let thread_shared = shared.clone();
    std::thread::Builder::new()
        .name("dockcap-worker".into())
        .spawn(move || {
            if demo {
                run_demo(thread_shared, ctx, rx);
            } else {
                run_real(thread_shared, ctx, rx);
            }
        })
        .expect("spawn worker thread");
    Worker {
        shared,
        commands: tx,
    }
}

trait FilterControl {
    fn set_filter(&mut self, filter: DisplayFilter);
}

impl FilterControl for MacBackend {
    fn set_filter(&mut self, filter: DisplayFilter) {
        MacBackend::set_filter(self, filter);
    }
}

impl FilterControl for SimBackend {
    fn set_filter(&mut self, filter: DisplayFilter) {
        SimBackend::set_filter(self, filter);
    }
}

/// The supervisor plus the bookkeeping shared by real and demo modes.
struct Core<B: Backend + FilterControl> {
    sup: Supervisor<B>,
    sched: ReconcileSchedule,
    shared: Arc<Mutex<Shared>>,
    ctx: eframe::egui::Context,
    start: Instant,
    stats: StatsHandle,
    last_stats: HashMap<DisplayId, DisplayStats>,
    last_report: Instant,
    last_publish: Instant,
    last_diag: Option<Instant>,
    capturing: bool,
    displays: Box<dyn FnMut() -> Vec<DisplayInfo>>,
    diagnostics: Box<dyn FnMut() -> Snapshot>,
}

impl<B: Backend + FilterControl> Core<B> {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn log(&self, line: impl Into<String>) {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.log.len() >= LOG_LIMIT {
            s.log.pop_front();
        }
        s.log.push_back(format!(
            "[{:>6.1}s] {}",
            self.now().as_secs_f64(),
            line.into()
        ));
    }

    fn record(&self, events: Vec<SupervisorEvent>) {
        for e in events {
            if matches!(
                &e,
                SupervisorEvent::StartFailed {
                    error: CaptureError::ContentQuery(_),
                    ..
                }
            ) {
                self.shared
                    .lock()
                    .unwrap_or_else(|x| x.into_inner())
                    .permission_problem = true;
            }
            self.log(e.to_string());
        }
    }

    fn reconcile(&mut self) {
        let now = self.now();
        let events = self.sup.reconcile(now);
        self.record(events);
        self.sched.done(now);
    }

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::SetCapturing(on) => {
                self.capturing = on;
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .capturing = on;
                if on {
                    self.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .permission_problem = false;
                    self.reconcile();
                } else {
                    let events = self.sup.shutdown();
                    self.record(events);
                }
            }
            Command::SetAllDisplays(all) => {
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .all_displays = all;
                self.sup.backend_mut().set_filter(if all {
                    DisplayFilter::All
                } else {
                    DisplayFilter::External
                });
                if self.capturing {
                    self.reconcile();
                }
            }
            Command::RefreshDiagnostics => self.last_diag = None,
        }
    }

    fn stream_stopped(&mut self, display: DisplayId, message: &str) {
        self.log(format!(
            "display {display}: stream stopped by system: {message}"
        ));
        let events = self.sup.on_stream_stopped(display, self.now());
        self.record(events);
    }

    /// One pass of the loop body that does not depend on how events are sourced.
    fn step(&mut self) {
        let now = self.now();
        if self.capturing {
            if self.sched.due(now).is_some() {
                self.reconcile();
            }
            let events = self.sup.tick(now);
            self.record(events);
        } else if self.sched.due(now).is_some() {
            self.sched.done(now);
        }

        if self
            .last_diag
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.last_diag = Some(Instant::now());
            let findings = analyze(&(self.diagnostics)());
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .findings = findings;
        }

        if self.last_publish.elapsed() >= Duration::from_millis(250) {
            self.last_publish = Instant::now();
            self.publish();
        }
    }

    fn publish(&mut self) {
        let displays = (self.displays)();
        let snap = self.stats.snapshot();
        let secs = self.last_report.elapsed().as_secs_f64();
        let mut fps = None;
        if secs >= 1.0 {
            fps = Some(
                snap.iter()
                    .map(|(id, s)| {
                        let before = self.last_stats.get(id).map_or(0, |b| b.frames);
                        (*id, s.frames.saturating_sub(before) as f64 / secs)
                    })
                    .collect::<HashMap<_, _>>(),
            );
            self.last_report = Instant::now();
            self.last_stats = snap.clone();
        }
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.displays = displays;
        s.active = self.sup.active_displays();
        s.given_up = self.sup.given_up_displays();
        s.retained = self.sup.retained_count();
        s.stats = snap;
        if let Some(fps) = fps {
            s.fps = fps;
        }
        drop(s);
        self.ctx.request_repaint();
    }

    fn shutdown(&mut self) {
        let events = self.sup.shutdown();
        self.record(events);
    }
}

fn new_core<B: Backend + FilterControl>(
    backend: B,
    shared: Arc<Mutex<Shared>>,
    ctx: eframe::egui::Context,
    stats: StatsHandle,
    displays: Box<dyn FnMut() -> Vec<DisplayInfo>>,
    diagnostics: Box<dyn FnMut() -> Snapshot>,
) -> Core<B> {
    let start = Instant::now();
    Core {
        sup: Supervisor::new(backend, RestartPolicy::default()),
        sched: ReconcileSchedule::new(ScheduleConfig::default(), Duration::ZERO),
        shared,
        ctx,
        start,
        stats,
        last_stats: HashMap::new(),
        last_report: Instant::now(),
        last_publish: Instant::now() - Duration::from_secs(1),
        last_diag: None,
        capturing: false,
        displays,
        diagnostics,
    }
}

fn sink_for(shared: &Arc<Mutex<Shared>>, stats: &StatsSink, id: DisplayId) -> CompositeSink {
    let (preview, handle) = PreviewSink::new(PREVIEW_WIDTH, PREVIEW_INTERVAL);
    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .previews
        .insert(id, handle);
    CompositeSink(vec![Box::new(stats.clone()), Box::new(preview)])
}

fn run_real(shared: Arc<Mutex<Shared>>, ctx: eframe::egui::Context, rx: Receiver<Command>) {
    let monitor = DisplayMonitor::new().ok();
    let (stats_sink, stats) = StatsSink::new();
    let (stream_tx, stream_rx) = event_channel();
    let factory_shared = shared.clone();
    let backend = MacBackend::new(
        DisplayFilter::External,
        CaptureConfig::default(),
        Box::new(move |id| {
            Box::new(sink_for(&factory_shared, &stats_sink, id)) as Box<dyn FrameSink>
        }),
        stream_tx,
    );
    let mut core = new_core(
        backend,
        shared,
        ctx,
        stats,
        Box::new(|| list_displays().unwrap_or_default()),
        Box::new(dockcap::registry::snapshot),
    );
    if monitor.is_none() {
        core.log("could not register for display change events; relying on periodic rescans");
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(cmd) => core.command(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(cmd) = rx.try_recv() {
            core.command(cmd);
        }
        if let Some(m) = &monitor {
            m.pump(Duration::from_millis(10));
            let now = core.now();
            for _ in m.try_events() {
                core.sched.note_event(now);
            }
        }
        while let Ok(StreamEvent::StoppedByError { display, message }) = stream_rx.try_recv() {
            core.stream_stopped(display, &message);
        }
        core.step();
    }
    core.shutdown();
}

/// A dock being unplugged and replugged, with the same monitors returning under new ids.
fn demo_topology(phase: u64) -> Vec<DisplayInfo> {
    let panel = sim::builtin(1);
    match phase {
        0..=7 => vec![
            panel,
            sim::external(10, Some("HDMI-OUT")),
            sim::external(11, Some("USBC-OUT")),
        ],
        8..=10 => vec![panel],
        _ => vec![
            panel,
            sim::external(20, Some("HDMI-OUT")),
            sim::external(21, Some("USBC-OUT")),
        ],
    }
}

/// The state read from a real machine when an HDMI adapter was plugged into a DisplayLink dock.
fn demo_diagnostics() -> Snapshot {
    let port = |n, connected, active: &[&str]| UsbcPort {
        number: n,
        connected,
        transports_active: active.iter().map(|s| s.to_string()).collect(),
        transports_supported: ["CC", "USB2", "USB3", "CIO", "DisplayPort"]
            .map(String::from)
            .to_vec(),
    };
    Snapshot {
        usb: vec![
            UsbDevice {
                name: "USB Type-C Digital AV Adapter".into(),
                vendor_id: 0x343C,
                product_id: 0,
                device_class: USB_CLASS_BILLBOARD,
            },
            UsbDevice {
                name: "Dell Universal Hybrid Video Dock".into(),
                vendor_id: DISPLAYLINK_VENDOR_ID,
                product_id: 0x6013,
                device_class: 0,
            },
        ],
        ports: Some(vec![
            port(1, true, &["CC", "USB3", "USB2"]),
            port(2, false, &[]),
            port(3, false, &[]),
        ]),
        displays: Vec::new(),
    }
}

/// A moving test card, so the preview path is exercised without capturing anything.
fn test_card(width: usize, height: usize, tick: u64, hue: u8) -> Vec<u8> {
    let mut px = vec![0u8; width * height * 4];
    let bar = (tick as usize * 6) % width;
    for y in 0..height {
        for x in 0..width {
            let i = (y * width + x) * 4;
            let on_bar = x.abs_diff(bar) < 8;
            let (r, g, b) = if on_bar {
                (255, 255, 255)
            } else {
                ((x * 255 / width) as u8, (y * 255 / height) as u8, hue)
            };
            px[i..i + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    px
}

fn run_demo(shared: Arc<Mutex<Shared>>, ctx: eframe::egui::Context, rx: Receiver<Command>) {
    let world = SimHandle::new(demo_topology(0));
    let (stats_sink, stats) = StatsSink::new();
    let backend = SimBackend::new(world.clone(), DisplayFilter::External);
    let world_for_displays = world.clone();
    let mut core = new_core(
        backend,
        shared.clone(),
        ctx,
        stats,
        Box::new(move || world_for_displays.with(|w| w.displays.clone())),
        Box::new(demo_diagnostics),
    );
    core.log("demo mode: simulated dock with test-card frames, nothing is captured");
    core.command(Command::SetCapturing(true));

    let mut feeders: HashMap<DisplayId, CompositeSink> = HashMap::new();
    let (mut tick, mut last_phase, mut last_frame) = (0u64, 0u64, Instant::now());
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(cmd) => core.command(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let phase = core.now().as_secs() % 24;
        if phase != last_phase && matches!(phase, 8 | 11) {
            world.with(|w| w.displays = demo_topology(phase));
            core.sched.note_event(core.now());
            core.log(if phase == 8 {
                "dock unplugged"
            } else {
                "dock replugged (new display ids)"
            });
        }
        last_phase = phase;
        core.step();

        // Feed a test card to every running session through the real sink types.
        let live = world.live();
        feeders.retain(|id, sink| {
            let keep = live.contains(id);
            if !keep {
                sink.end(*id);
            }
            keep
        });
        for id in &live {
            feeders.entry(*id).or_insert_with(|| {
                let mut sink = sink_for(&shared, &stats_sink, *id);
                sink.begin(*id);
                sink
            });
        }
        if last_frame.elapsed() >= Duration::from_millis(33) {
            last_frame = Instant::now();
            tick += 1;
            for (id, sink) in &mut feeders {
                let (w, h) = (640usize, 360usize);
                let meta = FrameMeta {
                    display_id: *id,
                    sequence: tick,
                    width: w,
                    height: h,
                    bytes_per_row: w * 4,
                    format: PixelFormat::Bgra8,
                    presentation_time: None,
                    dirty: DirtyRegion::default(),
                };
                let _ = sink.frame(&meta, &test_card(w, h, tick, (*id as u8).wrapping_mul(37)));
            }
        }
    }
    for (id, sink) in &mut feeders {
        sink.end(*id);
    }
    core.shutdown();
}
