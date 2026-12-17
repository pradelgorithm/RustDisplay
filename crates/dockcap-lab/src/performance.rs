//! Independent process measurements, never physical FPS or input-to-photon latency.
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
pub mod native;

pub const MAX_SAMPLES: usize = 10_000;
pub const MAX_PROCESSES: usize = 16;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub pid: i32,
    pub start_abstime: u64,
    pub executable_uuid: [u8; 16],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessSample {
    pub identity: Identity,
    pub user_ticks: u64,
    pub system_ticks: u64,
    pub resident_bytes: u64,
    pub footprint_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub elapsed_seconds: f64,
    pub processes: Vec<ProcessSample>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherDisplay {
    pub builtin: bool,
    pub vendor: Option<u32>,
    pub model: Option<u32>,
    pub logical_size: [f64; 2],
    pub backing_pixels: Option<(usize, usize)>,
    pub refresh_hz: Option<f64>,
    pub mirrored: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conditions {
    pub case: String,
    pub workload: String,
    pub hardware_and_environment: String,
    pub process_scope: String,
    pub host_model: String,
    pub os_build: String,
    pub transport_mode_user_declared: String,
    pub logical_size: [f64; 2],
    pub backing_pixels: Option<(usize, usize)>,
    pub os_refresh_hz: Option<f64>,
    pub display_count: usize,
    #[serde(default)]
    pub other_displays: Option<Vec<OtherDisplay>>,
    pub requested_seconds: u64,
    pub interval_ms: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuTimebase {
    pub numerator: u32,
    pub denominator: u32,
}
impl CpuTimebase {
    pub fn nanoseconds(self, ticks: u64) -> Result<u64> {
        if self.numerator == 0 || self.denominator == 0 {
            return Err("invalid Mach timebase".into());
        }
        Ok(u64::try_from(
            u128::from(ticks) * u128::from(self.numerator) / u128::from(self.denominator),
        )?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub schema_version: u8,
    pub cpu_timebase: CpuTimebase,
    pub driver: String,
    pub driver_version: String,
    pub conditions: Conditions,
    pub started_unix_seconds: u64,
    pub target_display_id: u32,
    pub target_display_uuid: Option<String>,
    pub process_executables: Vec<String>,
    pub complete: bool,
    pub failure: Option<String>,
    pub samples: Vec<Sample>,
    pub unmeasured: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub elapsed_seconds: f64,
    pub selected_process_cpu_seconds: f64,
    /// 100% is one logical CPU, not the whole machine.
    pub average_cpu_percent_one_core: f64,
    pub sampled_peak_resident_sum_bytes: u64,
    pub sampled_peak_footprint_sum_bytes: u64,
    pub footprint_end_minus_start_bytes: i128,
    pub samples: usize,
}

fn sums(sample: &Sample) -> Result<(u64, u64, u64)> {
    sample
        .processes
        .iter()
        .try_fold((0u64, 0u64, 0u64), |sum, p| {
            Ok((
                sum.0
                    .checked_add(p.user_ticks)
                    .and_then(|n| n.checked_add(p.system_ticks))
                    .ok_or("CPU counter overflow")?,
                sum.1
                    .checked_add(p.resident_bytes)
                    .ok_or("RSS sum overflow")?,
                sum.2
                    .checked_add(p.footprint_bytes)
                    .ok_or("footprint sum overflow")?,
            ))
        })
}

/// Labels describe the selected software and hardware path. Only the
/// DisplayLink family can be compared as drivers on the same dock.
pub fn known_driver(driver: &str) -> bool {
    same_dock_driver(driver)
        || matches!(
            driver,
            "native" | "instantview" | "j5create" | "sidecar" | "luna"
        )
}

fn same_dock_driver(driver: &str) -> bool {
    matches!(
        driver,
        "rustdisplay" | "displaylink" | "linklite" | "oizys" | "neolink"
    )
}

pub fn summarize(report: &Report) -> Result<Summary> {
    if report.schema_version != 2 || !report.complete || report.failure.is_some() {
        return Err(
            "incomplete or unsupported report; partial evidence retained, comparison refused"
                .into(),
        );
    }
    if !known_driver(&report.driver) {
        return Err("unknown driver label".into());
    }
    if !(1..=86400).contains(&report.conditions.requested_seconds)
        || !(250..=60000).contains(&report.conditions.interval_ms)
        || report
            .conditions
            .logical_size
            .iter()
            .any(|n| !n.is_finite() || *n <= 0.0)
    {
        return Err("invalid duration, interval or logical geometry".into());
    }
    if !(2..=MAX_SAMPLES).contains(&report.samples.len()) {
        return Err("report must have 2..=10000 samples".into());
    }
    let first = &report.samples[0];
    if !(1..=MAX_PROCESSES).contains(&first.processes.len())
        || report.process_executables.len() != first.processes.len()
    {
        return Err("select 1..=16 processes".into());
    }
    for (i, p) in first.processes.iter().enumerate() {
        if p.identity.pid <= 0
            || p.identity.start_abstime == 0
            || first.processes[..i]
                .iter()
                .any(|other| other.identity.pid == p.identity.pid)
        {
            return Err("missing or duplicate process identity".into());
        }
    }
    let mut peak_rss = 0;
    let mut peak_footprint = 0;
    for (index, sample) in report.samples.iter().enumerate() {
        if !sample.elapsed_seconds.is_finite()
            || sample.elapsed_seconds < 0.0
            || sample.processes.len() != first.processes.len()
        {
            return Err("invalid sample time or process coverage".into());
        }
        for (slot, process) in sample.processes.iter().enumerate() {
            if process.identity != first.processes[slot].identity {
                return Err("process exited, exec changed, or PID was reused".into());
            }
            if index > 0 {
                let previous = &report.samples[index - 1].processes[slot];
                if process.user_ticks < previous.user_ticks
                    || process.system_ticks < previous.system_ticks
                {
                    return Err("CPU counters went backwards".into());
                }
            }
        }
        if index > 0 && sample.elapsed_seconds <= report.samples[index - 1].elapsed_seconds {
            return Err("non-increasing sample times".into());
        }
        let (_, rss, footprint) = sums(sample)?;
        peak_rss = peak_rss.max(rss);
        peak_footprint = peak_footprint.max(footprint);
    }
    let last = report.samples.last().unwrap();
    let elapsed = last.elapsed_seconds - first.elapsed_seconds;
    if report.conditions.requested_seconds == 0
        || elapsed < report.conditions.requested_seconds as f64
    {
        return Err("measurement does not cover the requested duration".into());
    }
    let (cpu_first, _, footprint_first) = sums(first)?;
    let (cpu_last, _, footprint_last) = sums(last)?;
    let cpu = report.cpu_timebase.nanoseconds(cpu_last - cpu_first)? as f64 / 1e9;
    Ok(Summary {
        elapsed_seconds: elapsed,
        selected_process_cpu_seconds: cpu,
        average_cpu_percent_one_core: cpu / elapsed * 100.0,
        sampled_peak_resident_sum_bytes: peak_rss,
        sampled_peak_footprint_sum_bytes: peak_footprint,
        footprint_end_minus_start_bytes: i128::from(footprint_last) - i128::from(footprint_first),
        samples: report.samples.len(),
    })
}

pub fn compare(left: &Report, right: &Report) -> Result<String> {
    let a = summarize(left)?;
    let b = summarize(right)?;
    if left.driver != right.driver
        && !(same_dock_driver(&left.driver) && same_dock_driver(&right.driver))
    {
        return Err(
            "different hardware paths require separate summaries, not a same-dock comparison"
                .into(),
        );
    }
    if left.conditions != right.conditions {
        return Err("conditions differ: match workload, environment, selected-process scope, mode, scaling, host, duration and interval".into());
    }
    // A missing OS mode is not evidence that both modes are the same.
    if left.conditions.backing_pixels.is_none()
        || left.conditions.os_refresh_hz.is_none()
        || left.conditions.other_displays.is_none()
    {
        return Err("unknown display mode; cannot establish comparable runs".into());
    }
    let others = left.conditions.other_displays.as_ref().unwrap();
    if others.len() + 1 != left.conditions.display_count
        || others
            .iter()
            .any(|d| d.backing_pixels.is_none() || d.refresh_hz.is_none())
    {
        return Err("other-display mode coverage is incomplete".into());
    }
    let row = |name: &str, x: f64, y: f64| format!("| {name} | {x:.2} | {y:.2} |\n");
    let mut out = format!("# RustDisplay independent performance comparison\n\nA: {}. B: {}. Columns follow input order. Conditions match the recorded declarations; workload, cable, panel settings and process completeness still need human verification.\n\n| Metric | A | B |\n| --- | ---: | ---: |\n", left.driver, right.driver);
    out += &row("Elapsed seconds", a.elapsed_seconds, b.elapsed_seconds);
    out += &row(
        "Selected-process CPU seconds",
        a.selected_process_cpu_seconds,
        b.selected_process_cpu_seconds,
    );
    out += &row(
        "Average CPU % (100 = one core)",
        a.average_cpu_percent_one_core,
        b.average_cpu_percent_one_core,
    );
    out += &row(
        "Sampled peak RSS sum MiB",
        a.sampled_peak_resident_sum_bytes as f64 / 1048576.0,
        b.sampled_peak_resident_sum_bytes as f64 / 1048576.0,
    );
    out += &row(
        "Sampled peak footprint sum MiB",
        a.sampled_peak_footprint_sum_bytes as f64 / 1048576.0,
        b.sampled_peak_footprint_sum_bytes as f64 / 1048576.0,
    );
    out += &row(
        "Footprint end minus start MiB",
        a.footprint_end_minus_start_bytes as f64 / 1048576.0,
        b.footprint_end_minus_start_bytes as f64 / 1048576.0,
    );
    out += "\nNo overall winner inferred. Memory sums may include shared accounting, sampled peaks are not high-water marks, and growth alone does not establish a leak. Physical FPS, latency, image quality and energy remain unmeasured.\n";
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report() -> Report {
        let process = ProcessSample {
            identity: Identity {
                pid: 5,
                start_abstime: 7,
                executable_uuid: [1; 16],
            },
            user_ticks: 0,
            system_ticks: 0,
            resident_bytes: 100,
            footprint_bytes: 80,
        };
        let mut last = process.clone();
        last.user_ticks = 2_000_000_000;
        last.footprint_bytes = 60;
        Report {
            schema_version: 2,
            cpu_timebase: CpuTimebase {
                numerator: 1,
                denominator: 1,
            },
            driver: "rustdisplay".into(),
            driver_version: "test".into(),
            conditions: Conditions {
                case: "4k60".into(),
                workload: "idle".into(),
                hardware_and_environment: "same desk".into(),
                process_scope: "driver only".into(),
                host_model: "Mac".into(),
                os_build: "build".into(),
                transport_mode_user_declared: "3840x2160@60".into(),
                logical_size: [2304.0, 1296.0],
                backing_pixels: Some((4608, 2592)),
                os_refresh_hz: Some(60.0),
                display_count: 1,
                other_displays: Some(vec![]),
                requested_seconds: 4,
                interval_ms: 1000,
            },
            started_unix_seconds: 0,
            target_display_id: 84,
            target_display_uuid: None,
            process_executables: vec!["/driver".into()],
            complete: true,
            failure: None,
            samples: vec![
                Sample {
                    elapsed_seconds: 0.0,
                    processes: vec![process],
                },
                Sample {
                    elapsed_seconds: 4.0,
                    processes: vec![last],
                },
            ],
            unmeasured: vec![],
        }
    }
    #[test]
    fn apple_silicon_ticks_are_not_nanoseconds_and_overflow_fails() {
        let clock = CpuTimebase {
            numerator: 125,
            denominator: 3,
        };
        assert_eq!(clock.nanoseconds(24_000_000).unwrap(), 1_000_000_000);
        assert!(clock.nanoseconds(u64::MAX).is_err());
        assert!(CpuTimebase {
            numerator: 1,
            denominator: 0
        }
        .nanoseconds(1)
        .is_err());
        let mut old = report();
        old.schema_version = 1;
        assert!(summarize(&old).is_err());
    }
    #[test]
    fn cpu_uses_counter_deltas_and_actual_wall_time_memory_may_fall() {
        let s = summarize(&report()).unwrap();
        assert_eq!(s.average_cpu_percent_one_core, 50.0);
        assert_eq!(s.footprint_end_minus_start_bytes, -20);
    }
    #[test]
    fn changed_identity_and_partial_process_coverage_never_compare() {
        for change in 0..4 {
            let mut r = report();
            match change {
                0 => r.samples[1].processes[0].identity.start_abstime += 1,
                1 => r.samples[1].processes.clear(),
                2 => r.complete = false,
                _ => r.samples[1].elapsed_seconds = 0.0,
            };
            assert!(summarize(&r).is_err());
        }
    }
    #[test]
    fn alternatives_have_independent_summaries_and_cannot_impersonate_the_same_dock() {
        let a = report();
        let mut b = a.clone();
        for name in ["native", "instantview", "j5create", "sidecar", "luna"] {
            b.driver = name.into();
            assert!(summarize(&b).is_ok());
            assert!(compare(&a, &b).is_err());
            assert!(compare(&b, &b).is_ok());
        }
        for name in ["linklite", "oizys", "neolink"] {
            b.driver = name.into();
            assert!(compare(&a, &b).is_ok());
        }
        b.driver = "unknown".into();
        assert!(summarize(&b).is_err());
    }
    #[test]
    fn different_scaling_or_unknown_modes_refuse_comparison() {
        let a = report();
        let mut b = a.clone();
        b.conditions.logical_size[0] = 2560.0;
        assert!(compare(&a, &b).is_err());
        b = a.clone();
        b.conditions.backing_pixels = None;
        assert!(compare(&b, &b).is_err());
        b = a.clone();
        b.driver = "displaylink".into();
        assert!(compare(&a, &b).is_ok());
    }
}
