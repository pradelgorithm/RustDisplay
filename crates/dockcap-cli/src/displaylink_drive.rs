//! Explicit standalone driver command. No automatic vendor-app control.

use dockcap::{
    capture::{self, CaptureConfig, CaptureSession},
    display::{self, DisplayMonitor},
    displaylink::{
        self,
        codec::RidgeProfile,
        edid::Edid,
        preset::{Plan, Preset},
        scaling::{self, DesktopMode, DesktopSizes},
        session::Monitor,
        sink::{CaptureSink, SinkHandle, State},
    },
    driver_event::{DriverEvent, Lifecycle},
    virtual_display::{Config, VirtualDisplay},
};
use std::{
    io,
    sync::mpsc,
    time::{Duration, Instant},
};

const USAGE: &str = r#"usage: dockcap displaylink drive REGISTRY_ID CONNECTOR [--preset auto|quality|smooth|efficiency] [--seconds N] [--fps N] [--refresh HZ] [--mode-offset OFFSET] [--budget-mib N] [--hidpi-width LOGICAL_WIDTH] [--updates damage|full] [--codec-profile balanced|chroma-detail] [--events jsonl]

Create an independent virtual desktop and stream captured pixels to the dock.
Stop DisplayLink Manager before starting; RustDisplay never quits it automatically.

CONNECTOR is 0, 1 or auto. Auto requires exactly one validated monitor.

Options:
  --preset auto|quality|smooth|efficiency Select advertised timing, capture cap and scaling.
                          Use without --refresh, --mode-offset, --fps or --hidpi-width.
  --seconds N             Run for N seconds; 0 waits for Enter (default: 30).
  --fps N                 Capture cap (default: 30). Matching output refresh
                          follows the virtual source's native cadence.
  --refresh HZ            Select an advertised physical timing independently.
  --mode-offset OFFSET    Select a verified EDID timing by its source offset.
  --budget-mib N          Maximum encoded output size (default: 64 MiB).
  --hidpi-width WIDTH     Logical desktop width; backing renders at twice the
                          logical size, within a 128 MiB source-frame budget.
  --updates full|damage   Full frames (default) or changed-region delivery.
  --codec-profile PROFILE balanced (default) or experimental chroma-detail.
                          Both profiles are lossy.
  --events jsonl          Emit structured lifecycle events.

Exact-topology screen positions are saved under
~/Library/Application Support/Dock Capture/layouts.v1.
Cold startup, reconnect and sustained frame rates need broader physical testing.
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdatePolicy {
    Damage,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
struct Args {
    preset: Option<Preset>,
    profile: RidgeProfile,
    events_json: bool,
    registry: u64,
    connector: Option<u8>,
    seconds: u64,
    fps: u32,
    mode_offset: Option<usize>,
    refresh: Option<u16>,
    max_output_bytes: usize,
    hidpi_width: Option<u16>,
    updates: Option<UpdatePolicy>,
}
impl Args {
    fn parse(args: &[String]) -> Result<Self, String> {
        if args.len() < 2 {
            return Err(USAGE.into());
        }
        let registry = args[0].parse().map_err(|_| "invalid USB registry ID")?;
        let connector = match args[1].as_str() {
            "auto" => None,
            "0" => Some(0),
            "1" => Some(1),
            _ => return Err("connector must be 0, 1 or auto".into()),
        };
        if registry == 0 {
            return Err("registry must be nonzero".into());
        }
        let mut parsed = Self {
            preset: None,
            profile: RidgeProfile::Balanced,
            events_json: false,
            registry,
            connector,
            seconds: 30,
            fps: 30,
            mode_offset: None,
            refresh: None,
            max_output_bytes: 64 * 1024 * 1024,
            hidpi_width: None,
            updates: None,
        };
        let mut seen = std::collections::HashSet::new();
        let mut flags = args[2..].chunks_exact(2);
        for pair in &mut flags {
            if !seen.insert(pair[0].as_str()) {
                return Err(format!("duplicate option {}", pair[0]));
            }
            match pair[0].as_str() {
                "--preset" => {
                    parsed.preset = Some(match pair[1].as_str() {
                        "auto" => Preset::Automatic,
                        "quality" => Preset::Quality,
                        "smooth" => Preset::Smooth,
                        "efficiency" => Preset::Efficiency,
                        _ => {
                            return Err("preset must be auto, quality, smooth or efficiency".into())
                        }
                    })
                }
                "--events" => {
                    if pair[1] != "jsonl" {
                        return Err("events must be jsonl".into());
                    }
                    parsed.events_json = true;
                }
                "--codec-profile" => {
                    parsed.profile = pair[1].parse::<RidgeProfile>().map_err(|e| e.to_string())?
                }
                "--updates" => {
                    parsed.updates = Some(match pair[1].as_str() {
                        "damage" => UpdatePolicy::Damage,
                        "full" => UpdatePolicy::Full,
                        _ => return Err("updates must be damage or full".into()),
                    })
                }
                "--seconds" => parsed.seconds = pair[1].parse().map_err(|_| "invalid duration")?,
                "--fps" => parsed.fps = pair[1].parse().map_err(|_| "invalid frame rate")?,
                "--refresh" => {
                    parsed.refresh = Some(
                        pair[1]
                            .parse::<std::num::NonZeroU16>()
                            .map_err(|_| "refresh must be a positive16-bit frequency")?
                            .get(),
                    )
                }
                "--hidpi-width" => {
                    parsed.hidpi_width = Some(
                        pair[1]
                            .parse::<std::num::NonZeroU16>()
                            .map_err(|_| "HiDPI width must be a positive16-bit logical width")?
                            .get(),
                    )
                }
                "--mode-offset" => {
                    parsed.mode_offset = Some(if let Some(hex) = pair[1].strip_prefix("0x") {
                        usize::from_str_radix(hex, 16)
                            .map_err(|_| "invalid hexadecimal mode offset")?
                    } else {
                        pair[1].parse().map_err(|_| "invalid mode offset")?
                    })
                }
                "--budget-mib" => {
                    parsed.max_output_bytes = pair[1]
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_mul(1024 * 1024))
                        .filter(|&n| n > 0)
                        .ok_or("invalid output budget")?
                }
                _ => return Err(format!("unknown option {}", pair[0])),
            }
        }
        if !flags.remainder().is_empty() {
            return Err("option requires a value".into());
        }
        if parsed.preset.is_some()
            && ["--refresh", "--fps", "--hidpi-width", "--mode-offset"]
                .iter()
                .any(|key| seen.contains(key))
        {
            return Err(
                "a preset cannot be combined with explicit timing, capture rate or scaling".into(),
            );
        }
        if parsed.fps == 0 || parsed.fps > i32::MAX as u32 {
            return Err("frame rate must fit a positive capture time-scale".into());
        }
        if parsed.seconds != 0
            && Instant::now()
                .checked_add(Duration::from_secs(parsed.seconds))
                .is_none()
        {
            return Err("duration exceeds platform clock range".into());
        }
        Ok(parsed)
    }
}

fn select_monitor(monitors: &[Monitor], connector: Option<u8>) -> Result<&Monitor, &'static str> {
    match (connector, monitors) {
        (Some(index), _) => monitors
            .iter()
            .find(|m| m.connector == index)
            .ok_or("selected connector has no owned, validated physical EDID"),
        (None, [monitor]) => Ok(monitor),
        (None, []) => Err("no validated monitor on either dock output"),
        (None, _) => Err("multiple dock monitors detected, select connector 0 or 1 explicitly"),
    }
}

fn choose_mode<'a>(monitors: &'a [Monitor], args: &Args) -> Result<(Plan, Edid<'a>, u8), String> {
    let monitor = select_monitor(monitors, args.connector)?;
    let edid = Edid::parse(&monitor.edid).map_err(|e| e.to_string())?;
    if let Some(preset) = args.preset {
        let plan =
            preset
                .plan(&edid, monitor.connector)
                .ok_or(if preset == Preset::Efficiency {
                    "monitor does not advertise 1080p60 for Efficiency. Select Quality or Smooth"
                } else {
                    "monitor has no supported advertised desktop timing"
                })?;
        return Ok((plan, edid, monitor.connector));
    }
    let inventory = edid.detailed_timings();
    let mut choices: Vec<_> = inventory
        .iter()
        .filter(|entry| args.mode_offset.is_none_or(|o| o == entry.offset))
        .filter_map(|entry| {
            entry
                .result
                .as_ref()
                .ok()
                .map(|timing| (entry.preferred, *timing))
        })
        .filter(|(_, timing)| {
            args.refresh
                .is_none_or(|hz| timing.rounded_refresh_hz() == hz)
        })
        .filter(|(_, timing)| {
            timing
                .ridge_set_mode_body(monitor.connector, 0, &[0; 6])
                .is_ok()
        })
        .collect();
    choices.sort_by_key(|(preferred, timing)| {
        (
            !preferred,
            std::cmp::Reverse(u32::from(timing.dimensions().0) * u32::from(timing.dimensions().1)),
        )
    });
    let timing = choices
        .first()
        .ok_or(
            "no supported detailed timing matches the selected refresh/offset; no synthetic fallback is used",
        )?
        .1;
    if args.fps > u32::from(timing.rounded_refresh_hz()) {
        return Err("requested capture rate exceeds selected monitor refresh".into());
    }
    Ok((
        Plan {
            timing,
            fps: args.fps,
            hidpi_width: args.hidpi_width,
        },
        edid,
        monitor.connector,
    ))
}

/// Structured lifecycle has one format owner. A failed writer causes the normal
/// run cleanup path; it must never skip capture or dock teardown.
fn emit_event(
    enabled: bool,
    event: Lifecycle,
    source: Option<u32>,
    completed: Option<u64>,
) -> io::Result<()> {
    if !enabled {
        return Ok(());
    }
    write_event(&DriverEvent::new(event, source, completed))
}

fn write_event(event: &DriverEvent) -> io::Result<()> {
    use io::Write;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, event)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub fn run(args: &[String]) -> i32 {
    if matches!(args,[flag] if flag=="--help") {
        println!("{USAGE}");
        return 0;
    }
    let args = match Args::parse(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let events_json = args.events_json;
    match setup_and_run(args) {
        Ok(()) => {
            if let Err(error) = emit_event(events_json, Lifecycle::Stopped, None, None) {
                eprintln!("driver events: {error}");
                return 1;
            }
            0
        }
        Err(error) => {
            let _ = emit_event(events_json, Lifecycle::Failed, None, None);
            eprintln!("standalone driver: {error}");
            1
        }
    }
}

struct Connection {
    connector: u8,
    control: displaylink::session::ControlSession,
    plan: Plan,
    layout_identity: Option<dockcap::layout::Identity>,
    previous: Vec<dockcap::layout::Identity>,
    display_name: String,
    edid: Vec<u8>,
}

fn connect(args: &Args) -> Result<Connection, Box<dyn std::error::Error>> {
    let device = displaylink::usb::devices()?
        .into_iter()
        .find(|device| device.registry_entry_id() == args.registry)
        .ok_or("USB registry ID is not currently present")?;
    let mut link = displaylink::link::ControlLink::open_ridge(&device)?;
    link.initialize(|stage, result| {
        eprintln!(
            "{stage}: {}",
            if result.is_ok() {
                "completed"
            } else {
                "unconfirmed"
            }
        )
    })?;
    let authentication =
        displaylink::session::authenticate(&mut link, |event| eprintln!("{event}"))?;
    let mut control = authentication.engage(link, |event| eprintln!("{event}"))?;
    let monitors = match args.connector {
        Some(index) => {
            control.initialize_selected_monitors(&[index], |event| eprintln!("{event}"))?
        }
        None => control.initialize_monitors(|event| eprintln!("{event}"))?,
    };
    let (plan, edid, connector) = match choose_mode(&monitors, args) {
        Ok(choice) => choice,
        Err(error) => {
            let issue = match (args.connector, monitors.len()) {
                (None, 2..) => Lifecycle::OutputAmbiguous,
                (_, 0) => Lifecycle::OutputMissing,
                _ => Lifecycle::NoTiming,
            };
            emit_event(args.events_json, issue, None, None)?;
            return Err(error.into());
        }
    };
    let display_name = match edid.product_name() {
        Some(name) => format!("{name} (RustDisplay)"),
        None => format!("RustDisplay {}", connector + 1),
    };
    eprintln!("connector {}: display name {display_name}", connector);
    let (layout_identity, previous) = match dockcap::layout::native::dock_identities(
        args.registry,
        connector,
        edid.supplied_bytes(),
    ) {
        Ok((identity, previous)) => (Some(identity), previous),
        Err(error) => {
            eprintln!("layout persistence unavailable: {error}");
            (None, Vec::new())
        }
    };
    Ok(Connection {
        connector,
        control,
        plan,
        layout_identity,
        previous,
        display_name,
        edid: edid.supplied_bytes().to_vec(),
    })
}

/// Direct known-colour diagnostic: bypass desktop creation and capture so a
/// black desktop cannot be mistaken for failed scanout. Uses advertised modes.
#[derive(Clone, Copy)]
pub enum Pattern {
    Colours,
    Detail,
    Red,
}

pub fn run_pattern(values: &[String], pattern: Pattern) -> i32 {
    let detailed = matches!(pattern, Pattern::Detail);
    let args = match Args::parse(values) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    if args.hidpi_width.is_some() || args.updates.is_some() || args.events_json {
        eprintln!("--hidpi-width, --updates and --events apply only to desktop drive");
        return 2;
    }
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let Connection {
            connector,
            mut control,
            plan: Plan { timing, .. },
            ..
        } = connect(&args)?;
        let (width, height) = timing.dimensions();
        let colours = [
            ("red", [0, 0, 255, 255]),
            ("green", [0, 255, 0, 255]),
            ("blue", [255, 0, 0, 255]),
            ("white", [255; 4]),
        ];
        let first = displaylink::video::BgraSurface::solid(width, height, colours[0].1)?;
        control.set_codec_profile(args.profile)?;
        control.start_video(connector, timing, &first, args.max_output_bytes)?;
        let gradient: Vec<u8> = if detailed {
            (0..usize::from(height))
                .flat_map(|y| {
                    (0..usize::from(width)).flat_map(move |x| {
                        [
                            (x * 255 / usize::from(width)) as u8,
                            (y * 255 / usize::from(height)) as u8,
                            ((x + y) % 256) as u8,
                            255,
                        ]
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let checker: Vec<u8> = if detailed {
            (0..usize::from(height))
                .flat_map(|y| {
                    (0..usize::from(width)).flat_map(move |x| {
                        let v = if (x / 8 + y / 8) % 2 == 0 { 255 } else { 0 };
                        [v, v, v, 255]
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let stop_rx = stop_signal(args.events_json);
        let started = Instant::now();
        let output = (|| -> Result<(), Box<dyn std::error::Error>> {
            let mut previous = None;
            let mut completed = 0u64;
            let mut last_report = Instant::now();
            while (args.seconds == 0 || started.elapsed() < Duration::from_secs(args.seconds))
                && stop_rx.try_recv().is_err()
            {
                let index = if matches!(pattern, Pattern::Red) {
                    0
                } else if detailed {
                    (started.elapsed().as_secs() as usize / 5) % 3
                } else {
                    (started.elapsed().as_secs() as usize / 2) % colours.len()
                };
                let name = if detailed {
                    ["red", "gradient", "8px checkerboard"][index]
                } else {
                    colours[index].0
                };
                if previous != Some(index) {
                    eprintln!(
                        "pattern {} t={:.1}s: {width}x{height}@{}Hz connector={}",
                        name,
                        started.elapsed().as_secs_f64(),
                        timing.rounded_refresh_hz(),
                        connector
                    );
                    previous = Some(index);
                }
                let frame = if detailed && index != 0 {
                    let pixels = if index == 1 { &gradient } else { &checker };
                    displaylink::video::BgraSurface::new(
                        width,
                        height,
                        usize::from(width) * 4,
                        pixels,
                    )?
                } else {
                    displaylink::video::BgraSurface::solid(width, height, colours[index].1)?
                };
                control.present_frame(connector, &frame, args.max_output_bytes)?;
                completed += 1;
                if last_report.elapsed() >= Duration::from_secs(1) {
                    eprintln!("pattern active t={:.1}s completed_updates={completed} control_counters={:?}", started.elapsed().as_secs_f64(), control.counters());
                    last_report = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        })();
        let stopped = control.stop_video(connector, args.max_output_bytes);
        let remaining = control.retry_video_cleanup();
        output?;
        stopped?;
        if remaining != 0 {
            return Err(format!("{remaining} video transfers remain unreaped").into());
        }
        eprintln!("pattern test stopped; dock shutdown acknowledged");
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pattern test: {error}");
            1
        }
    }
}

fn setup_and_run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let driver_started = Instant::now();
    // These preflights read authorization/ABI state without prompting or creating
    // a virtual display. A failed exclusive USB open also leaves the desktop alone.
    dockcap::virtual_display::check_availability()?;
    if !capture::has_screen_recording_access() {
        return Err("Screen Recording access is not granted; authorize this executable before starting the dock driver".into());
    }
    let Connection {
        connector,
        mut control,
        plan: Plan {
            timing,
            fps,
            hidpi_width,
        },
        layout_identity,
        previous,
        display_name,
        edid,
    } = connect(&args)?;
    // Two paths to one monitor are not two working connections. Before any
    // virtual display exists, refuse to add a duplicate desktop for a panel
    // macOS already drives over a native DisplayPort transport.
    let native = dockcap::registry::native_display_edids();
    if native
        .iter()
        .any(|sink| dockcap::layout::Identity::same_panel(&edid, sink))
    {
        emit_event(args.events_json, Lifecycle::NativeOutput, None, None)?;
        return Err(format!(
            "connector {connector}: {display_name} is already driven natively by macOS over DisplayPort; not creating a duplicate desktop"
        )
        .into());
    }
    eprintln!(
        "connector {connector}: {} native DisplayPort sink(s) with an EDID, none is this monitor",
        native.len()
    );
    let damage_updates = args.updates.unwrap_or(UpdatePolicy::Full) == UpdatePolicy::Damage;
    control.set_damage_updates(damage_updates)?;
    control.set_codec_profile(args.profile)?;
    eprintln!(
        "codec_profile={} experimental={} RGB-lossless=false",
        args.profile,
        args.profile.is_experimental()
    );
    eprintln!(
        "video delivery={}",
        if damage_updates {
            "changed strips with idle replay"
        } else {
            "full-frame fallback"
        }
    );
    let (width, height) = timing.dimensions();
    // Only a supervising menu opts into the extended layout event. Standalone
    // commands and older supervisors keep the original preset behavior.
    let sizes = match (
        args.events_json && args.preset.is_some(),
        &layout_identity,
        std::env::var_os(scaling::SIZES_ENV),
    ) {
        (true, Some(id), Some(json)) => {
            let prefs = scaling::parse_preferences(json.as_encoded_bytes())?;
            Some(DesktopSizes::new(
                (width, height),
                hidpi_width,
                if args.preset == Some(Preset::Efficiency)
                    || (args.preset == Some(Preset::Automatic) && (width, height) == (1920, 1080))
                {
                    scaling::Scale::Native
                } else {
                    prefs.get(id).copied().unwrap_or_default()
                },
            ))
        }
        _ => None,
    };
    let desktop = match sizes {
        Some(sizes) => sizes.active().ok_or("Invalid preset desktop size")?,
        None => DesktopMode::for_output((width, height), hidpi_width)?,
    };
    let serial = match &layout_identity {
        Some(identity) => identity.virtual_serial(),
        // Unidentified docks cannot safely retain layouts across reconnects.
        None => (args.registry as u32)
            .wrapping_mul(0x9e3779b9)
            .wrapping_add(u32::from(connector) + 1)
            .max(1),
    };
    let existing = display::list_displays()?;
    if existing.iter().any(|d| d.serial == Some(serial)) {
        return Err("virtual-display serial already exists; refusing identity reuse".into());
    }
    let mut events = DisplayMonitor::new()?;
    let (numerator, denominator) = timing.refresh_ratio();
    let virtual_display = VirtualDisplay::create(&Config {
        width: desktop.pixels.0,
        height: desktop.pixels.1,
        hi_dpi: desktop.hi_dpi,
        refresh_hz: numerator as f64 / denominator as f64,
        serial,
        name: display_name.clone(),
    })?;
    let id = virtual_display.display_id();
    if existing.iter().any(|d| d.id == id) {
        return Err(
            "new virtual display reused an existing numeric ID; ownership unresolved".into(),
        );
    }

    let known_layout = layout_identity
        .as_ref()
        .and_then(|identity| {
            let path = dockcap::layout::native::default_path().ok()?;
            Some(std::iter::once(identity).chain(&previous).any(|key| {
                dockcap::layout::native::saved_for_geometry(&path, key, &existing, desktop.logical)
                    .unwrap_or(false)
            }))
        })
        .unwrap_or(false);
    if !known_layout {
        // Only a source without an exact saved topology receives a computed
        // fallback position. Known layouts are restored after HiDPI selection.
        virtual_display.extend_right_of(&existing)?;
    }
    eprintln!(
        "virtual source allocated id={id}; backing={}x{} logical={}x{} transport={width}x{height} refresh={}/{}",
        desktop.pixels.0,desktop.pixels.1,desktop.logical.0,desktop.logical.1,numerator, denominator
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Enumerate before inspecting the new ID: CoreGraphics maintains a
        // per-process display cache which direct mode queries may not refresh.
        let online = display::online_display_ids()?;
        let info = display::display_info(id);
        if online.contains(&id)
            && info.is_active
            && info.bounds.width > 0.0
            && info.bounds.height > 0.0
        {
            if info.mirrors.is_some() {
                return Err("virtual source is mirrored rather than an extended desktop".into());
            }
            // ScreenCaptureKit scales this owned desktop to the explicitly
            // configured transport size. The sink checks every actual frame's
            // dimensions; source-mode metadata is not the pixel buffer contract.
            eprintln!(
                "virtual source active: bounds={}x{} pixels={:?}; capture output={width}x{height}",
                info.bounds.width, info.bounds.height, info.pixel_size
            );
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "virtual display did not become an active desktop: {info:?}; online={:?}",
                display::online_display_ids()?
            )
            .into());
        }
        events.pump(Duration::from_millis(20));
    }
    configure_native_source(id, serial, &desktop, &events)?;
    let mut layout_tracker = layout_identity.clone().and_then(|identity| {
        let result = (|| {
            let path = dockcap::layout::native::default_path()?;
            let mut tracker = dockcap::layout::native::Tracker::open(
                path,
                dockcap::layout::native::Binding {
                    id,
                    serial,
                    identity,
                },
            )?;
            if tracker.restore_with_legacy(&previous)? {
                eprintln!("Restored saved monitor positions for the exact matched topology");
            }
            tracker.arm()?;
            Ok::<_, dockcap::layout::Error>(tracker)
        })();
        match result {
            Ok(tracker) => Some(tracker),
            Err(error) => {
                eprintln!("layout persistence disabled without changing saved data: {error}");
                None
            }
        }
    });
    let (sink, handle) = CaptureSink::new(control, id, connector, timing, args.max_output_bytes)?;
    let config = CaptureConfig {
        // This virtual source is programmed at the selected timing. Avoid a
        // second independent capture throttle when both rates match; retain an
        // explicit throttle for callers intentionally requesting fewer frames.
        frame_rate: if fps == u32::from(timing.rounded_refresh_hz()) {
            capture::FrameRate::DisplayRefresh
        } else {
            capture::FrameRate::Capped(fps)
        },
        size: Some((usize::from(width), usize::from(height))),
        ..Default::default()
    };
    eprintln!(
        "capture cadence={:?} queue_depth={} requested_fps={}",
        config.frame_rate, config.queue_depth, fps
    );
    let (sender, stream_events) = capture::event_channel();
    let session = match CaptureSession::start_owned(id, &config, Box::new(sink), sender) {
        Ok(session) => session,
        Err(failure) => {
            let primary = format!("capture start failed: {}", failure.error);
            eprintln!("{primary}");
            if let Some(session) = failure.session {
                stop_capture(session, &events);
            }
            let cleanup = close_sink(&handle).err().map(|error| error.to_string());
            drop(virtual_display);
            return Err(shutdown_errors(Some(primary), cleanup, None)
                .expect("primary start failure is present")
                .into());
        }
    };
    eprintln!("virtual_source={id} connector={} {}x{}; press Enter to stop. USB submission is not physical scanout verification.",connector,width,height);
    let stop_rx = stop_signal(args.events_json);
    let started = Instant::now();
    let mut last_report_at = Instant::now();
    let mut last_completed_frames = 0u64;
    let mut first_frame_reported = false;
    let mut run_error = None;
    loop {
        events.pump(Duration::from_millis(20));
        // This command owns a fixed virtual source rather than reconciling
        // topology events. Drain notifications so a long run cannot retain them.
        for event in events.try_events() {
            if let Some(tracker) = layout_tracker.as_mut() {
                tracker.observe(event.raw_flags);
            }
        }
        if let Some(tracker) = layout_tracker.as_mut() {
            if let Err(error) = tracker.poll() {
                eprintln!("layout persistence disabled: {error}");
                layout_tracker = None;
            }
        }
        if let Err(error) = handle.maintain() {
            run_error = Some(error.to_string());
            break;
        }
        let snapshot = match handle.snapshot() {
            Ok(s) => s,
            Err(e) => {
                run_error = Some(e.to_string());
                break;
            }
        };
        if snapshot.state == State::Failed {
            run_error = snapshot.failure;
            break;
        }
        if let Ok(event) = stream_events.try_recv() {
            run_error = Some(format!("capture ended: {event:?}"));
            break;
        }
        if snapshot.completed_frames == 0 && started.elapsed() > Duration::from_secs(10) {
            run_error = Some("no frame reached the dock sink within10seconds".into());
            break;
        }
        if !first_frame_reported && snapshot.completed_frames > 0 {
            eprintln!(
                "first completed desktop frame after {:.3}s",
                driver_started.elapsed().as_secs_f64()
            );
            if let Err(error) = emit_event(
                args.events_json,
                Lifecycle::Ready,
                Some(id),
                Some(snapshot.completed_frames),
            ) {
                run_error = Some(format!("driver event output failed: {error}"));
                break;
            }
            if args.events_json {
                if let Some(identity) = layout_identity.as_ref() {
                    let mut event = DriverEvent::new(Lifecycle::Layout, Some(id), None);
                    event.layout = Some(dockcap::driver_event::SourceLayout {
                        serial,
                        identity: identity.clone(),
                        sizes,
                        output: Some(format!(
                            "{display_name} · Output {connector} · {width}×{height} · {} Hz",
                            timing.rounded_refresh_hz()
                        )),
                    });
                    if let Err(error) = write_event(&event) {
                        run_error = Some(format!("driver layout event failed: {error}"));
                        break;
                    }
                }
            }
            first_frame_reported = true;
        }
        if last_report_at.elapsed() >= Duration::from_secs(1) {
            let capture_timing = session.take_timing();
            eprintln!(
                "capture boundary frames={} source_gap_mean_ms={:?} source_gap_max_ms={:.2} arrival_gap_mean_ms={:?} arrival_gap_max_ms={:.2} sink_lock_mean_ms={:?} sink_lock_max_ms={:.2} sink_work_mean_ms={:?} sink_work_max_ms={:.2} missing_pts={} nonmonotonic_pts={}; source gaps include idle time, sink work includes encode and USB",
                capture_timing.frames,
                capture_timing.source_gaps.mean_ms(), capture_timing.source_gaps.maximum.as_secs_f64() * 1000.0,
                capture_timing.arrival_gaps.mean_ms(), capture_timing.arrival_gaps.maximum.as_secs_f64() * 1000.0,
                capture_timing.lock_wait.mean_ms(), capture_timing.lock_wait.maximum.as_secs_f64() * 1000.0,
                capture_timing.sink_work.mean_ms(), capture_timing.sink_work.maximum.as_secs_f64() * 1000.0,
                capture_timing.missing_timestamps, capture_timing.nonmonotonic_timestamps,
            );
            let fps = snapshot
                .completed_frames
                .saturating_sub(last_completed_frames) as f64
                / last_report_at.elapsed().as_secs_f64();
            eprintln!(
                "submitted_frames={} completed_frames={} delivered_fps={fps:.1} sink_state={:?}",
                snapshot.submitted_frames, snapshot.completed_frames, snapshot.state
            );
            if snapshot.completed_frames > 0 {
                if let Err(error) = emit_event(
                    args.events_json,
                    Lifecycle::Progress,
                    Some(id),
                    Some(snapshot.completed_frames),
                ) {
                    run_error = Some(format!("driver event output failed: {error}"));
                    break;
                }
            }
            last_completed_frames = snapshot.completed_frames;
            last_report_at = Instant::now();
        }
        if stop_rx.try_recv().is_ok()
            || (args.seconds != 0 && started.elapsed() >= Duration::from_secs(args.seconds))
        {
            break;
        }
    }
    if let Some(error) = &run_error {
        eprintln!("desktop run failed: {error}");
    }
    if let Some(tracker) = layout_tracker.as_mut() {
        if let Err(error) = tracker.checkpoint() {
            eprintln!("layout checkpoint failed; previous saved positions retained: {error}");
        }
    }
    let counters = session.counters();
    stop_capture(session, &events);
    let closed = close_sink(&handle);
    eprintln!(
        "capture stopped; dock shutdown={}; counters={counters:?}",
        if closed.is_ok() {
            "acknowledged"
        } else {
            "failed"
        }
    );
    drop(virtual_display);
    eprintln!("virtual source owner released id={id}; awaiting removal");
    let removal = (|| -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("virtual source removal was not confirmed before the deadline".into());
            }
            match capture::display_is_capturable(id, remaining) {
                Ok(false) => return Ok(()),
                Ok(true) => {}
                // Do not launch another query after an unresolved/error reply.
                // A failed inventory query establishes neither presence nor absence.
                Err(error) => return Err(format!("virtual source removal is unknown: {error}")),
            }
            events.pump(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            );
        }
    })();
    let notifications = events
        .unregister()
        .err()
        .map(|error| format!("display notification cleanup unconfirmed: {error}"));
    let verification = match (removal.err(), notifications) {
        (Some(removal), Some(notifications)) => Some(format!("{removal}; {notifications}")),
        (removal, notifications) => removal.or(notifications),
    };
    if let Some(error) =
        shutdown_errors(run_error, closed.err().map(|e| e.to_string()), verification)
    {
        return Err(error.into());
    }
    if counters.frames_delivered == 0 {
        return Err("capture delivered no frames".into());
    }
    eprintln!("capture stopped; virtual source absent from fresh capture inventory; counters={counters:?}. Physical monitor output still requires visual verification.");
    Ok(())
}

/// Keep the run failure first while retaining each independent cleanup result.
fn shutdown_errors(
    run: Option<String>,
    shutdown: Option<String>,
    removal: Option<String>,
) -> Option<String> {
    let mut errors = Vec::new();
    if let Some(error) = run {
        errors.push(error);
    }
    if let Some(error) = shutdown {
        errors.push(format!("shutdown: {error}"));
    }
    if let Some(error) = removal {
        errors.push(error);
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// Internal fresh-process adapter. The parent retains the actual source owner;
/// the platform boundary rechecks ID, serial, vendor, active state and mode.
pub fn run_mode_helper(args: &[String]) -> i32 {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let [id, serial, width, height, logical_width, logical_height] = args else {
            return Err("invalid owned-mode request".into());
        };
        dockcap::virtual_display::configure_owned_mode(
            id.parse()?,
            serial.parse()?,
            (width.parse()?, height.parse()?),
            (logical_width.parse()?, logical_height.parse()?),
        )?;
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("owned virtual mode: {error}");
            1
        }
    }
}

struct ModeHelper(std::process::Child);
impl Drop for ModeHelper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            if let Err(error) = self.0.wait() {
                // Do not release the parent's virtual owner while an owned
                // helper's termination remains unconfirmed.
                eprintln!("owned-mode helper cleanup unconfirmed: {error}; terminating with source retained until process teardown");
                std::process::exit(1);
            }
        }
    }
}

fn configure_native_source(
    id: u32,
    serial: u32,
    desktop: &DesktopMode,
    events: &DisplayMonitor,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::{Command, Stdio};
    let child = Command::new(std::env::current_exe()?)
        .args([
            "displaylink",
            "_owned-source-mode",
            &id.to_string(),
            &serial.to_string(),
            &desktop.pixels.0.to_string(),
            &desktop.pixels.1.to_string(),
            &desktop.logical.0.to_string(),
            &desktop.logical.1.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut child = ModeHelper(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait()? {
            if !status.success() {
                return Err(format!("native source mode helper failed: {status}").into());
            }
            eprintln!("source mode selected: backing={}x{} logical={}x{} HiDPI={}; physical quality still requires visual verification",desktop.pixels.0, desktop.pixels.1, desktop.logical.0, desktop.logical.1, desktop.hi_dpi);
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("native source mode helper timed out".into());
        }
        events.pump(Duration::from_millis(20));
    }
}

fn stop_signal(stop_on_eof: bool) -> mpsc::Receiver<()> {
    let (stop_tx, stop_rx) = mpsc::channel();
    std::thread::spawn(move || {
        if wait_for_stop_input(&mut io::stdin().lock()).unwrap_or(false) || stop_on_eof {
            let _ = stop_tx.send(());
        }
    });
    stop_rx
}

/// Consume a line without retaining arbitrary pasted/piped input. Nonempty
/// EOF keeps the original stop-signal behavior; empty EOF is not a stop request.
fn wait_for_stop_input(input: &mut impl io::Read) -> io::Result<bool> {
    let mut chunk = [0; 64];
    let mut seen = false;
    loop {
        match input.read(&mut chunk) {
            Ok(0) => return Ok(seen),
            Ok(count) => {
                seen = true;
                if chunk[..count].contains(&b'\n') {
                    return Ok(true);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn close_sink(handle: &SinkHandle) -> Result<(), Box<dyn std::error::Error>> {
    if let Err(error) = handle.shutdown() {
        let remaining = handle.retry_cleanup()?;
        return Err(
            format!("dock shutdown failed: {error}; unreaped transfers={remaining}").into(),
        );
    }
    Ok(())
}

fn stop_capture(mut session: CaptureSession, events: &DisplayMonitor) {
    for _ in 0..3 {
        match session.stop_with_timeout(Duration::from_secs(5)) {
            Ok(()) => return,
            Err(failure) => {
                eprintln!("capture stop retry: {}", failure.error);
                session = failure.session;
                events.pump(Duration::from_millis(100));
            }
        }
    }
    // All resource owners are still on this stack. Avoid removing the virtual
    // source under a stream whose stop has never been acknowledged. Process
    // teardown releases them together rather than pretending shutdown succeeded.
    eprintln!("capture stop remains unconfirmed; terminating with source and session retained until process teardown");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_geometry_keeps_wire_timing_separate_from_hidpi_backing_and_points() {
        let native = DesktopMode::for_output((3840, 2160), None).unwrap();
        assert_eq!(native.pixels, (3840, 2160));
        assert_eq!(native.logical, native.pixels);
        assert!(!native.hi_dpi);
        for (width, height) in [(1920, 1080), (2560, 1440), (3008, 1692)] {
            let source = DesktopMode::for_output((3840, 2160), Some(width)).unwrap();
            assert_eq!(source.logical, (width, height));
            assert_eq!(source.pixels, (width * 2, height * 2));
            assert!(source.hi_dpi);
        }
        for width in [0, 1, 2561, 16384, 32768, 65535] {
            assert!(DesktopMode::for_output((3840, 2160), Some(width)).is_err());
        }
        assert!(DesktopMode::for_output((0, 2160), Some(2560)).is_err());
    }
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }
    #[test]
    fn presets_never_override_explicit_requests() {
        for option in ["--fps", "--mode-offset", "--refresh", "--hidpi-width"] {
            for values in [
                ["1", "auto", option, "60", "--preset", "quality"],
                ["1", "auto", "--preset", "smooth", option, "60"],
            ] {
                assert!(Args::parse(&args(&values)).is_err());
            }
        }
        assert!(Args::parse(&args(&["1", "0", "--preset", "invalid"])).is_err());
    }

    #[test]
    fn automatic_selection_follows_one_monitor_and_refuses_ambiguity() {
        let auto = Args::parse(&args(&["1", "auto"])).unwrap().connector;
        assert_eq!(auto, None);
        let monitors = [0, 1].map(|connector| Monitor {
            connector,
            edid: Vec::new(),
        });
        assert!(select_monitor(&[], auto).is_err());
        assert!(select_monitor(&monitors, auto).is_err());
        for m in &monitors {
            assert_eq!(
                select_monitor(std::slice::from_ref(m), auto)
                    .unwrap()
                    .connector,
                m.connector
            );
            assert_eq!(
                select_monitor(&monitors, Some(m.connector))
                    .unwrap()
                    .connector,
                m.connector
            );
        }
    }

    #[test]
    fn mode_choice_respects_connector_offset_and_missing_timing_facts() {
        let mut edid = vec![0; 128];
        edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        edid[18..20].copy_from_slice(&[1, 4]);
        edid[24] = 2;
        edid[54..72].copy_from_slice(&[
            2, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0, 0xfd, 0x1e, 0x11, 0,
            0, 0x1e,
        ]);
        edid[127] = 0u8.wrapping_sub(edid.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)));
        let monitors = [Monitor { connector: 1, edid }];
        let mut selected = Args::parse(&args(&["1", "1", "--mode-offset", "54"])).unwrap();
        assert_eq!(
            choose_mode(&monitors, &selected)
                .unwrap()
                .0
                .timing
                .dimensions(),
            (1920, 1080)
        );
        let quality = Args::parse(&args(&["1", "auto", "--preset", "quality"])).unwrap();
        let (plan, _, port) = choose_mode(&monitors, &quality).unwrap();
        assert_eq!((port, plan.fps, plan.hidpi_width), (1, 60, None));
        let efficiency = Args::parse(&args(&["1", "auto", "--preset", "efficiency"])).unwrap();
        let (plan, _, _) = choose_mode(&monitors, &efficiency).unwrap();
        assert_eq!(
            (plan.timing.dimensions(), plan.fps, plan.hidpi_width),
            ((1920, 1080), 60, None)
        );
        let auto = Args::parse(&args(&["1", "auto", "--preset", "auto"])).unwrap();
        assert_eq!(choose_mode(&monitors, &auto).unwrap().0, plan);
        selected.mode_offset = Some(72);
        assert!(choose_mode(&monitors, &selected).is_err());
        selected.mode_offset = Some(54);
        selected.connector = Some(0);
        assert!(choose_mode(&monitors, &selected).is_err());
        selected.connector = Some(1);
        selected.fps = 120;
        assert!(choose_mode(&monitors, &selected).is_err());
        let empty = [Monitor {
            connector: 1,
            edid: vec![0; 128],
        }];
        assert!(choose_mode(&empty, &selected).is_err());
    }

    #[test]
    fn refresh_selects_physical_timing_independently_of_capture_cap() {
        let mut edid = vec![0; 128];
        edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        edid[18..20].copy_from_slice(&[1, 4]);
        edid[24] = 2;
        let mut dtd = [
            2, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0, 0xfd, 0x1e, 0x11, 0,
            0, 0x1e,
        ];
        edid[54..72].copy_from_slice(&dtd);
        dtd[..2].copy_from_slice(&29700u16.to_le_bytes());
        edid[72..90].copy_from_slice(&dtd);
        edid[127] = 0u8.wrapping_sub(edid.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)));
        let monitors = [Monitor { connector: 1, edid }];
        let mut selected =
            Args::parse(&args(&["1", "1", "--refresh", "120", "--fps", "60"])).unwrap();
        assert_eq!(
            choose_mode(&monitors, &selected)
                .unwrap()
                .0
                .timing
                .rounded_refresh_hz(),
            120
        );
        selected.mode_offset = Some(54);
        assert!(choose_mode(&monitors, &selected).is_err());
        selected.mode_offset = None;
        selected.refresh = Some(144);
        assert!(choose_mode(&monitors, &selected).is_err());
        selected.refresh = Some(60);
        selected.fps = 120;
        assert!(choose_mode(&monitors, &selected).is_err());
    }

    #[test]
    fn arguments_preserve_explicit_selection_and_reject_invalid_or_ambiguous_inputs() {
        let parsed = Args::parse(&args(&[
            "4298325638",
            "1",
            "--seconds",
            "0",
            "--mode-offset",
            "0x36",
            "--fps",
            "24",
            "--hidpi-width",
            "2560",
            "--updates",
            "full",
            "--codec-profile",
            "chroma-detail",
        ]))
        .unwrap();
        assert_eq!(parsed.profile, RidgeProfile::ChromaDetail);
        assert_eq!(
            Args::parse(&args(&["1", "1"])).unwrap().profile,
            RidgeProfile::Balanced
        );
        assert_eq!(parsed.hidpi_width, Some(2560));
        assert_eq!(parsed.updates, Some(UpdatePolicy::Full));
        assert_eq!(
            (
                parsed.registry,
                parsed.connector,
                parsed.seconds,
                parsed.fps,
                parsed.mode_offset
            ),
            (4298325638, Some(1), 0, 24, Some(54))
        );
        for invalid in [
            vec!["0", "0"],
            vec!["1", "2"],
            vec!["1", "0", "--fps", "0"],
            vec!["1", "0", "--refresh", "0"],
            vec!["1", "0", "--refresh", "65536"],
            vec!["1", "0", "--hidpi-width", "0"],
            vec!["1", "0", "--hidpi-width", "65536"],
            vec!["1", "0", "--updates", "fast"],
            vec!["1", "0", "--events", "text"],
            vec!["1", "0", "--codec-profile", "lossless"],
            vec![
                "1",
                "0",
                "--codec-profile",
                "balanced",
                "--codec-profile",
                "chroma-detail",
            ],
            vec!["1", "0", "--seconds"],
            vec!["1", "0", "--fps", "30", "--fps", "60"],
            vec!["1", "0", "--garbage", "1"],
            vec!["1", "0", "--budget-mib", "18446744073709551615"],
        ] {
            assert!(Args::parse(&args(&invalid)).is_err());
        }
    }
    #[test]
    fn removal_query_failure_does_not_mask_run_or_shutdown_failure() {
        assert_eq!(
            shutdown_errors(
                Some("capture failed".into()),
                Some("USB unreaped".into()),
                Some("removal unknown: query timeout".into())
            )
            .as_deref(),
            Some("capture failed; shutdown: USB unreaped; removal unknown: query timeout")
        );
        assert_eq!(
            shutdown_errors(None, None, Some("removal unknown".into())).as_deref(),
            Some("removal unknown")
        );
        assert_eq!(shutdown_errors(None, None, None), None);
    }
    #[test]
    fn stop_input_handles_large_lines_and_eof_with_bounded_reads() {
        struct LargeLine {
            remaining: usize,
            maximum_read: usize,
        }
        impl io::Read for LargeLine {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.maximum_read = self.maximum_read.max(buffer.len());
                if self.remaining == 0 {
                    buffer[0] = b'\n';
                    return Ok(1);
                }
                let count = buffer.len().min(self.remaining);
                buffer[..count].fill(b'x');
                self.remaining -= count;
                Ok(count)
            }
        }
        let mut line = LargeLine {
            remaining: 1_000_000,
            maximum_read: 0,
        };
        assert!(wait_for_stop_input(&mut line).unwrap());
        assert_eq!(line.maximum_read, 64);
        assert!(!wait_for_stop_input(&mut &b""[..]).unwrap());
        assert!(wait_for_stop_input(&mut &b"unterminated"[..]).unwrap());
    }
}
