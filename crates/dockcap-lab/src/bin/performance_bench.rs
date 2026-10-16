//! RustDisplay read-only A/B recorder. Never launches, stops or reconfigures drivers.
use dockcap_lab::performance::{self, Report, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
};

const HELP: &str = "RustDisplay independent benchmark\n\nperformance_bench record --driver rustdisplay|displaylink|native --driver-version VERSION --case CASE --workload WORKLOAD --environment DESCRIPTION --scope DESCRIPTION --transport-mode MODE --display ID --pid PID [--pid PID...] --seconds N [--interval-ms N] --output NEW.json\nperformance_bench summarize RUN.json\nperformance_bench compare A.json B.json\n\nRead-only explicit process selection. No driver switch, monitor rearrangement, or workload generation.\nCPU uses counter deltas; 100%=one core. RSS/footprint sums cover selected PIDs only.\nRecord after warm-up. Use separate runs for the driver, WindowServer, and workload process scopes.\nPhysical FPS, latency, energy and panel fidelity are not measured by this recorder.";

#[derive(Debug)]
struct Args {
    values: BTreeMap<String, String>,
    pids: Vec<i32>,
    output: PathBuf,
    seconds: u64,
    interval_ms: u64,
    display: u32,
}
impl Args {
    fn parse(args: &[String]) -> Result<Self> {
        let mut values = BTreeMap::new();
        let mut pids = BTreeSet::new();
        let mut pairs = args.chunks_exact(2);
        for pair in &mut pairs {
            let key = pair[0].as_str();
            let value = &pair[1];
            if key == "--pid" {
                let pid = value.parse::<i32>()?;
                if pid <= 0 || pids.contains(&pid) {
                    return Err("PID must be positive and unique".into());
                }
                if pids.len() >= performance::MAX_PROCESSES {
                    return Err("select at most16 unique PIDs".into());
                }
                pids.insert(pid);
            } else {
                if !matches!(
                    key,
                    "--driver"
                        | "--driver-version"
                        | "--case"
                        | "--workload"
                        | "--environment"
                        | "--scope"
                        | "--transport-mode"
                        | "--display"
                        | "--seconds"
                        | "--interval-ms"
                        | "--output"
                ) {
                    return Err(format!("unknown option {key}").into());
                }
                if values.insert(key.to_owned(), value.clone()).is_some() {
                    return Err(format!("duplicate option {key}").into());
                }
            }
        }
        if !pairs.remainder().is_empty() {
            return Err("option requires a value".into());
        }
        for key in [
            "--driver",
            "--driver-version",
            "--case",
            "--workload",
            "--environment",
            "--scope",
            "--transport-mode",
            "--display",
            "--seconds",
            "--output",
        ] {
            let value = values.get(key).ok_or_else(|| format!("missing {key}"))?;
            if value.is_empty()
                || (key != "--output"
                    && (value.len() > 1024 || value.chars().any(char::is_control)))
            {
                return Err(format!("invalid or oversized {key}").into());
            }
        }
        if !matches!(
            values["--driver"].as_str(),
            "rustdisplay" | "displaylink" | "native"
        ) {
            return Err("unknown driver label".into());
        }
        let seconds = values["--seconds"].parse::<u64>()?;
        let interval_ms = values
            .get("--interval-ms")
            .map_or(Ok(1000), |s| s.parse::<u64>())?;
        if !(1..=86400).contains(&seconds)
            || !(250..=60000).contains(&interval_ms)
            || seconds * 1000 / interval_ms + 2 > performance::MAX_SAMPLES as u64
        {
            return Err(
                "duration/interval exceed bounds: 1..86400 seconds, 250..60000ms, <=10000 samples"
                    .into(),
            );
        }
        if !(1..=performance::MAX_PROCESSES).contains(&pids.len()) {
            return Err("select 1..=16 unique PIDs".into());
        }
        let display = values["--display"].parse()?;
        let output = PathBuf::from(&values["--output"]);
        Ok(Self {
            values,
            pids: pids.into_iter().collect(),
            output,
            seconds,
            interval_ms,
            display,
        })
    }
}

fn read_report(path: &str) -> Result<Report> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err("report exceeds64MiB comparison read budget".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(target_os = "macos")]
fn record(args: Args) -> Result<()> {
    use dockcap::display::list_displays;
    use performance::{native, Conditions, Sample};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    let displays = list_displays()?;
    let target = displays
        .iter()
        .find(|d| d.id == args.display)
        .ok_or("target display is not online")?;
    if !target.bounds.is_valid()
        || !target.is_active
        || target.is_asleep
        || target.mirrors.is_some()
        || displays.iter().any(|d| d.mirrors == Some(args.display))
    {
        return Err("target must be active, awake and unmirrored".into());
    }
    let mode = |d: &dockcap::topology::DisplayInfo| {
        (
            d.id,
            d.uuid.clone(),
            d.vendor,
            d.model,
            d.bounds,
            d.pixel_size,
            d.refresh_hz,
            d.is_active,
            d.is_asleep,
            d.mirrors,
        )
    };
    let initial_topology: Vec<_> = displays.iter().map(mode).collect();
    let baseline: Vec<_> = args
        .pids
        .iter()
        .map(|&pid| native::sample(pid))
        .collect::<Result<_>>()?;
    let executables: Vec<_> = args
        .pids
        .iter()
        .map(|&pid| native::executable(pid))
        .collect::<Result<_>>()?;
    for (pid, first) in args.pids.iter().zip(&baseline) {
        if native::sample(*pid)?.identity != first.identity {
            return Err("process identity changed during initial path lookup".into());
        }
    }
    let mut report = Report {
        schema_version: 2,
        cpu_timebase: native::cpu_timebase()?,
        driver: args.values["--driver"].clone(),
        driver_version: args.values["--driver-version"].clone(),
        conditions: Conditions {
            case: args.values["--case"].clone(),
            workload: args.values["--workload"].clone(),
            hardware_and_environment: args.values["--environment"].clone(),
            process_scope: args.values["--scope"].clone(),
            host_model: native::sysctl_string(c"hw.model")?,
            os_build: native::sysctl_string(c"kern.osversion")?,
            transport_mode_user_declared: args.values["--transport-mode"].clone(),
            logical_size: [target.bounds.width, target.bounds.height],
            backing_pixels: target.pixel_size,
            os_refresh_hz: target.refresh_hz,
            display_count: displays.len(),
            other_displays: Some(
                displays
                    .iter()
                    .filter(|d| d.id != args.display)
                    .map(|d| performance::OtherDisplay {
                        builtin: d.is_builtin,
                        vendor: d.vendor,
                        model: d.model,
                        logical_size: [d.bounds.width, d.bounds.height],
                        backing_pixels: d.pixel_size,
                        refresh_hz: d.refresh_hz,
                        mirrored: d.mirrors.is_some(),
                    })
                    .collect(),
            ),
            requested_seconds: args.seconds,
            interval_ms: args.interval_ms,
        },
        started_unix_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        target_display_id: target.id,
        target_display_uuid: target.uuid.clone(),
        process_executables: executables,
        complete: false,
        failure: None,
        samples: Vec::new(),
        unmeasured: vec![
            "physical_panel_fps".into(),
            "input_to_photon_latency".into(),
            "panel_image_fidelity".into(),
            "energy".into(),
            "unselected_processes".into(),
            "driver_internal_delivery".into(),
        ],
    };
    report
        .samples
        .try_reserve_exact((args.seconds * 1000 / args.interval_ms + 2) as usize)?;
    // Refuse overwrite before measuring. A killed recorder leaves a visibly
    // incomplete file, never a previous run disguised as a new result.
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args.output)?;
    output.write_all(
        b"{\"complete\":false,\"failure\":\"recorder interrupted before report finalization\"}\n",
    )?;
    output.flush()?;
    let started = Instant::now();
    let interval = Duration::from_millis(args.interval_ms);
    loop {
        let batch = (|| -> Result<Vec<_>> {
            if list_displays()?.iter().map(mode).collect::<Vec<_>>() != initial_topology {
                return Err("display topology or mode changed during run".into());
            }
            let processes: Vec<_> = args
                .pids
                .iter()
                .map(|&pid| native::sample(pid))
                .collect::<Result<_>>()?;
            for (p, first) in processes.iter().zip(&baseline) {
                if p.identity != first.identity {
                    return Err("process exited, exec changed or PID was reused".into());
                }
            }
            Ok(processes)
        })();
        match batch {
            Ok(processes) => report.samples.push(Sample {
                elapsed_seconds: started.elapsed().as_secs_f64(),
                processes,
            }),
            Err(e) => {
                report.failure = Some(e.to_string());
                break;
            }
        }
        let first = report.samples[0].elapsed_seconds;
        let deadline = started + Duration::from_secs_f64(first) + Duration::from_secs(args.seconds);
        if report.samples.last().unwrap().elapsed_seconds - first >= args.seconds as f64 {
            report.complete = true;
            break;
        }
        if report.samples.len() >= performance::MAX_SAMPLES {
            report.failure = Some("sample budget exhausted".into());
            break;
        }
        let next = (Instant::now() + interval).min(deadline);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    if report.complete {
        if let Err(error) = performance::summarize(&report) {
            report.complete = false;
            report.failure = Some(error.to_string());
        }
    }
    use std::io::{Seek, SeekFrom};
    output.seek(SeekFrom::Start(0))?;
    output.set_len(0)?;
    serde_json::to_writer(&mut output, &report)?;
    output.write_all(b"\n")?;
    output.sync_all()?;
    let summary = performance::summarize(&report)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    eprintln!(
        "saved {} (selected processes only; not a panel FPS benchmark)",
        args.output.display()
    );
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "arguments must be representable as UTF-8".into())
        })
        .collect::<Result<_>>()?;
    if args.is_empty() || args == ["--help"] {
        println!("{HELP}");
        return Ok(());
    }
    match args[0].as_str() {
        "record" => {
            let parsed = Args::parse(&args[1..])?;
            #[cfg(target_os = "macos")]
            {
                record(parsed)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = parsed;
                Err("record requires macOS".into())
            }
        }
        "summarize" if args.len() == 2 => {
            let report = read_report(&args[1])?;
            let summary = performance::summarize(&report)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "driver": report.driver, "driver_version": report.driver_version,
                    "conditions": report.conditions, "summary": summary
                }))?
            );
            Ok(())
        }
        "compare" if args.len() == 3 => {
            println!(
                "{}",
                performance::compare(&read_report(&args[1])?, &read_report(&args[2])?)?
            );
            Ok(())
        }
        _ => Err(HELP.into()),
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("performance_bench: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_boundaries_are_rejected_before_recording() {
        let input="--driver rustdisplay --driver-version test --case 4k --workload idle --environment desk --scope driver --transport-mode 4k60 --display 84 --pid 5 --seconds 30 --output unused.json";
        let args: Vec<String> = input.split_whitespace().map(str::to_owned).collect();
        assert!(Args::parse(&args).is_ok());
        for extra in [
            vec!["--pid", "5"],
            vec!["--seconds", "10"],
            vec!["--unknown", "x"],
            vec!["--pid", "0"],
        ] {
            let mut bad = args.clone();
            bad.extend(extra.into_iter().map(str::to_owned));
            assert!(Args::parse(&bad).is_err());
        }
        let too_many = args
            .iter()
            .map(|s| if s == "30" { "86400".into() } else { s.clone() })
            .collect::<Vec<_>>();
        assert!(Args::parse(&too_many).is_err());
    }
}
