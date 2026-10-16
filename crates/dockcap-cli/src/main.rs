//! `dockcap` command line: list displays, watch reconfiguration events, capture into a stats sink.

#[cfg(target_os = "macos")]
mod displaylink_cmd;
#[cfg(target_os = "macos")]
mod displaylink_drive;

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("dockcap supports macOS only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("list") => cmd::list(),
        Some("virtual-api") => cmd::virtual_api(),
        Some("diag") => cmd::diag(&args[1..]),
        Some("displaylink") => displaylink_cmd::run(&args[1..]),
        Some("watch") => cmd::watch(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(30)),
        Some("capture") => match cmd::CaptureArgs::parse(&args[1..]) {
            Ok(a) => cmd::capture(a),
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        _ => {
            eprintln!(
                "usage: dockcap list\n       dockcap diag [--watch SECONDS]\n       dockcap watch [seconds]\n       dockcap capture [--seconds N] [--fps N] [--all | --display ID ...]\n       dockcap displaylink firmware PATH.spkg\n       dockcap displaylink packet PATH.bin\n       dockcap displaylink queries\n       dockcap displaylink usb\n       dockcap displaylink query REGISTRY_ID fb|fc|fd|fe\n       dockcap displaylink drive --help\n       dockcap virtual-api"
            );
            2
        }
    };
    std::process::exit(code);
}

#[cfg(target_os = "macos")]
mod cmd {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use dockcap::capture::{event_channel, CaptureConfig, DisplayFilter, MacBackend, StreamEvent};
    use dockcap::display::{list_displays, DisplayMonitor};
    use dockcap::error::CaptureError;
    use dockcap::policy::RestartPolicy;
    use dockcap::schedule::{ReconcileSchedule, ScheduleConfig};
    use dockcap::sink::{DisplayStats, StatsSink};
    use dockcap::supervisor::{Supervisor, SupervisorEvent};
    use dockcap::DisplayId;

    pub fn virtual_api() -> i32 {
        match dockcap::virtual_display::check_availability() {
            Ok(()) => {
                println!("virtual display classes and selector ABIs available; no display created");
                0
            }
            Err(error) => {
                eprintln!("virtual display unavailable: {error}");
                1
            }
        }
    }

    fn hex(v: Option<u32>) -> String {
        v.map_or_else(|| "unknown".into(), |v| format!("{v:#06x}"))
    }

    pub fn list() -> i32 {
        match list_displays() {
            Ok(displays) => {
                println!("{} online display(s)", displays.len());
                for d in displays {
                    let px = d
                        .pixel_size
                        .map_or("unknown".into(), |(w, h)| format!("{w}x{h}"));
                    let hz = d.refresh_hz.map_or("unknown".into(), |h| format!("{h:.0}"));
                    let mirrors = d.mirrors.map_or("no".into(), |m| m.to_string());
                    println!(
                        "id={} {} px={px} pos=({:.0},{:.0}) size={:.0}x{:.0}pt hz={hz} rot={:.0} main={} active={} asleep={} mirrors={mirrors} vendor={} model={}",
                        d.id,
                        if d.is_builtin { "builtin" } else { "external" },
                        d.bounds.x, d.bounds.y, d.bounds.width, d.bounds.height,
                        d.rotation_degrees, d.is_main, d.is_active, d.is_asleep,
                        hex(d.vendor), hex(d.model),
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        }
    }

    /// Explains why a connected monitor might not appear, from the machine's current state.
    fn print_report(snap: &dockcap::diag::Snapshot) -> i32 {
        use dockcap::diag::{analyze, Severity, DISPLAYLINK_VENDOR_ID, USB_CLASS_BILLBOARD};

        println!("displays: {} online", snap.displays.len());
        for d in &snap.displays {
            let px = d
                .pixel_size
                .map_or("unknown".into(), |(w, h)| format!("{w}x{h}"));
            println!(
                "  id={} {} {px}",
                d.id,
                if d.is_builtin { "builtin" } else { "external" }
            );
        }
        println!("usb devices of interest:");
        let mut any = false;
        for d in &snap.usb {
            let kind = if d.vendor_id == DISPLAYLINK_VENDOR_ID {
                "displaylink"
            } else if d.device_class == USB_CLASS_BILLBOARD {
                "billboard"
            } else {
                continue;
            };
            any = true;
            println!(
                "  [{kind}] {} (vendor {:#06x}, product {:#06x})",
                d.name, d.vendor_id, d.product_id
            );
        }
        if !any {
            println!("  none");
        }
        match &snap.ports {
            None => println!("usb-c ports: unknown (not readable on this system)"),
            Some(ports) => {
                println!("usb-c ports:");
                for p in ports {
                    let state = if p.connected { "connected" } else { "free" };
                    println!(
                        "  port {}: {state} [{}]",
                        p.number,
                        p.transports_active.join(", ")
                    );
                }
            }
        }
        let findings = analyze(snap);
        println!("findings:");
        if findings.is_empty() {
            println!("  none");
        }
        for f in &findings {
            let tag = if f.severity == Severity::Warning {
                "warning"
            } else {
                "info"
            };
            println!("  [{tag}] {}", f.code);
            println!("    observed:  {}", f.observed);
            if let Some(i) = &f.inferred {
                println!("    inferred:  {i}");
            }
            if let Some(s) = &f.suggestion {
                println!("    suggest:   {s}");
            }
        }
        i32::from(findings.iter().any(|f| f.severity == Severity::Warning))
    }

    /// One line summarising everything the watcher compares between polls.
    fn summary(snap: &dockcap::diag::Snapshot) -> String {
        use dockcap::diag::{DISPLAYLINK_VENDOR_ID, USB_CLASS_BILLBOARD};
        let displays: Vec<String> = snap.displays.iter().map(|d| d.id.to_string()).collect();
        let usb: Vec<String> = snap
            .usb
            .iter()
            .filter(|d| {
                d.vendor_id == DISPLAYLINK_VENDOR_ID || d.device_class == USB_CLASS_BILLBOARD
            })
            .map(|d| d.name.clone())
            .collect();
        let ports = snap.ports.as_ref().map_or("unknown".to_string(), |ps| {
            ps.iter()
                .map(|p| {
                    let state = if p.connected {
                        p.transports_active.join("+")
                    } else {
                        "free".into()
                    };
                    format!("{}:{state}", p.number)
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
        format!(
            "displays=[{}] ports=[{ports}] devices=[{}]",
            displays.join(","),
            usb.join("; ")
        )
    }

    /// Explains why a connected monitor might not appear. With `--watch N`, polls for N seconds,
    /// prints every change, and stops as soon as a new display appears.
    pub fn diag(args: &[String]) -> i32 {
        let watch = match args {
            [] => None,
            [flag, n] if flag == "--watch" => match n.parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    eprintln!("error: bad --watch value");
                    return 2;
                }
            },
            _ => {
                eprintln!("usage: dockcap diag [--watch SECONDS]");
                return 2;
            }
        };
        let Some(seconds) = watch else {
            return print_report(&dockcap::registry::snapshot());
        };

        let start = Instant::now();
        let mut last = dockcap::registry::snapshot();
        let initial: std::collections::HashSet<_> = last.displays.iter().map(|d| d.id).collect();
        println!("[{:>5.1}s] start: {}", 0.0, summary(&last));
        println!("watching for {seconds}s; stops when a new display appears");
        while start.elapsed() < Duration::from_secs(seconds) {
            std::thread::sleep(Duration::from_millis(500));
            let now = dockcap::registry::snapshot();
            if summary(&now) != summary(&last) {
                println!(
                    "[{:>5.1}s] change: {}",
                    start.elapsed().as_secs_f64(),
                    summary(&now)
                );
            }
            let appeared = now.displays.iter().any(|d| !initial.contains(&d.id));
            last = now;
            if appeared {
                println!("a new display appeared:");
                return print_report(&last).min(0);
            }
        }
        println!("no new display appeared in {seconds}s; final state:");
        print_report(&last).max(1)
    }

    pub fn watch(seconds: u64) -> i32 {
        let monitor = match DisplayMonitor::new() {
            Ok(m) => m,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        };
        eprintln!("watching display changes for {seconds}s (connect/disconnect or change a mode)");
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            monitor.pump(Duration::from_millis(250));
            for ev in monitor.try_events() {
                println!(
                    "display {}: {:?} (raw flags {:#x})",
                    ev.display, ev.changes, ev.raw_flags
                );
            }
        }
        0
    }

    pub struct CaptureArgs {
        seconds: u64,
        fps: u32,
        filter: DisplayFilter,
    }

    impl CaptureArgs {
        pub fn parse(args: &[String]) -> Result<Self, String> {
            let (mut seconds, mut fps, mut all, mut ids) =
                (10u64, 60u32, false, Vec::<DisplayId>::new());
            let mut it = args.iter();
            while let Some(a) = it.next() {
                let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
                match a.as_str() {
                    "--seconds" => {
                        seconds = value("--seconds")?.parse().map_err(|_| "bad --seconds")?
                    }
                    "--fps" => fps = value("--fps")?.parse().map_err(|_| "bad --fps")?,
                    "--display" => {
                        ids.push(value("--display")?.parse().map_err(|_| "bad --display")?)
                    }
                    "--all" => all = true,
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            if all && !ids.is_empty() {
                return Err("--all and --display are mutually exclusive".into());
            }
            let filter = if all {
                DisplayFilter::All
            } else if ids.is_empty() {
                DisplayFilter::External
            } else {
                DisplayFilter::Ids(ids)
            };
            Ok(Self {
                seconds,
                fps,
                filter,
            })
        }
    }

    fn describe(e: &SupervisorEvent) -> String {
        let hint = match e {
            SupervisorEvent::StartFailed {
                error: CaptureError::ContentQuery(_),
                ..
            } => " (grant Screen Recording to the app running this terminal, then retry)",
            _ => "",
        };
        format!("{e}{hint}")
    }

    fn stats_line(
        id: DisplayId,
        now: &DisplayStats,
        before: Option<&DisplayStats>,
        secs: f64,
    ) -> String {
        let fps = (now.frames - before.map_or(0, |b| b.frames)) as f64 / secs;
        let cov = now
            .mean_dirty_coverage()
            .map_or("n/a".into(), |c| format!("{:.1}%", c * 100.0));
        let size = now
            .last_size
            .map_or("?".into(), |(w, h)| format!("{w}x{h}"));
        format!(
            "display {id}: {fps:5.1} fps  {size}  frames={} dirty~{cov} no-damage-info={}",
            now.frames, now.frames_without_damage_info
        )
    }

    pub fn capture(args: CaptureArgs) -> i32 {
        let monitor = match DisplayMonitor::new() {
            Ok(m) => m,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        };
        let (stats_sink, stats) = StatsSink::new();
        let (events_tx, events_rx) = event_channel();
        let config = CaptureConfig {
            frame_rate: dockcap::capture::FrameRate::Capped(args.fps),
            ..CaptureConfig::default()
        };
        let backend = MacBackend::new(
            args.filter,
            config,
            Box::new(move |_| Box::new(stats_sink.clone())),
            events_tx,
        );
        let mut supervisor = Supervisor::new(backend, RestartPolicy::default());

        let start = Instant::now();
        let print =
            |events: Vec<SupervisorEvent>| events.iter().for_each(|e| eprintln!("{}", describe(e)));
        print(supervisor.reconcile(start.elapsed()));

        let mut schedule = ReconcileSchedule::new(ScheduleConfig::default(), start.elapsed());
        let mut last_report = Instant::now();
        let mut last_stats: HashMap<DisplayId, DisplayStats> = HashMap::new();
        while start.elapsed() < Duration::from_secs(args.seconds) {
            monitor.pump(Duration::from_millis(100));
            // Events are coalesced: a dock reconnect sends a burst, and acting on its first
            // notifications would start streams on half-configured displays. A periodic
            // resync also covers changes macOS never announces, such as waking from sleep.
            for _ in monitor.try_events() {
                schedule.note_event(start.elapsed());
            }
            if schedule.due(start.elapsed()).is_some() {
                print(supervisor.reconcile(start.elapsed()));
                schedule.done(start.elapsed());
            }
            while let Ok(StreamEvent::StoppedByError { display, message }) = events_rx.try_recv() {
                eprintln!("display {display}: stream stopped by system: {message}");
                print(supervisor.on_stream_stopped(display, start.elapsed()));
            }
            print(supervisor.tick(start.elapsed()));

            if last_report.elapsed() >= Duration::from_secs(1) {
                let secs = last_report.elapsed().as_secs_f64();
                last_report = Instant::now();
                let snap = stats.snapshot();
                let mut ids: Vec<_> = snap.keys().copied().collect();
                ids.sort_unstable();
                for id in ids {
                    println!("{}", stats_line(id, &snap[&id], last_stats.get(&id), secs));
                }
                last_stats = snap;
            }
        }

        print(supervisor.shutdown());
        let total: u64 = stats.snapshot().values().map(|s| s.frames).sum();
        let retained = supervisor.retained_count();
        println!("done: {total} frames total, {retained} session(s) retained");
        if retained > 0 {
            1
        } else {
            0
        }
    }
}
