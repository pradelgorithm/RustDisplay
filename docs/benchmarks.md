# RustDisplay Bench

The latest [encoder profiling pass](encoder-performance.md) reports offline
before/after improvements. It does not replace the matched live DisplayLink
comparison below or establish a new live driver CPU percentage.

An independent, reproducible comparison of **RustDisplay**, **DisplayLink
Manager**, and, where the same monitor can be connected directly, **native video**.
This is our test protocol, not Synaptics certification or a copy of its private
test suite. No overall product winner has been established.

Synaptics publicly describes low latency, text/graphics quality, changed-content
updates and link-aware compression in [How DisplayLink works](https://www.synaptics.com/products/displaylink-graphics/corporate/how).
It describes ecosystem interoperability testing in its
[certification material](https://www.synaptics.com/cn/products/displaylink-graphics/integrated-chipsets/dl-4000).
These motivate the coverage below; they do not disclose the internal test cases,
thresholds, instruments or full methodology. Research checked 2026-10-16.

## Test matrix

| Case | Fixed workload | Record | Verification |
| --- | --- | --- | --- |
| Idle | Static desktop, no pointer motion | CPU, RSS, footprint | No continuously changing menu clock in test region |
| Office | Same scrolling text and moving window | CPU, presentation cadence, corruption | Identical content, viewport and speed |
| Motion | Full-window moving gradient and bar | CPU, memory, frame gaps | Generated source frames are distinct from panel frames |
| 1080p60 video | Same local clip, player, codec and window | CPU, dropped source frames, panel cadence | Record clip SHA-256, player version and actual source FPS |
| 2160p60 video | Same local clip, player and fullscreen state | CPU, memory, panel cadence | YouTube adaptive quality is not a controlled source |
| Text/detail | Static fonts, colour edges, fine checkerboard | Sharpness, chroma damage, corruption | Same physical output, scaling, browser zoom and colour settings |
| Latency | Visible source counter / input flash and panel | Median, p95 and maximum delay | High-speed camera or suitable capture hardware; software capture omits the dock decoder/panel |
| Two screens | TV workload plus fixed Acer workload | Per-driver and system cost, both panels | Record which output is DisplayLink and which is DP Alt Mode |
| USB contention | Same video plus controlled dock traffic | Cadence, CPU, audio/network disruption | Identical peripheral and traffic; separate from unloaded case |
| Reconnect | 10 USB disconnect/reconnect cycles | Time to usable image, both screens, positions | A registered display is not a working image |
| Cold start / wake | 5 powered-off dock starts; 10 wake cycles | Recovery time, output and layout | Record power-off time, macOS permissions and login state |
| Soak | Repeat fixed video/office phases for 4–8 hours | Footprint trend, CPU, failures and end cleanup | Check after warm-up and return-to-idle; growth alone is not a leak diagnosis |

Start with **1080p60** at one pixel per point. Test **4K60** and **1440p120** as
separate comparisons only if both drivers expose the same mode. Never put a
1440p120 result beside 4K60 and attribute the difference solely to the driver.

## Fair comparison rules

1. Keep the same Mac, OS build, dock, output, cable and monitor input. Record
   physical transport resolution/refresh, logical workspace and backing pixels
   separately. Our 2304×1296 workspace can use a 4608×2592 backing image while
   the dock sends 3840×2160. CoreGraphics does not verify that physical signal.
2. Keep AC power, power mode, HDR, colour settings, monitor picture mode, other
   displays and browser/player settings fixed. Stop builds, indexing and unrelated
   video. Record deviations rather than quietly adjusting the result.
3. Build everything first. Warm up for 30 seconds, measure for at least 60 seconds,
   and repeat three times per driver. Counterbalance order (for example ABBAAB).
   Keep cold starts separate from warm operation and retain all runs, including
   failures. Report per-run values and median/range, not just the best run.
4. Only one driver may own the dock. The recorder never switches drivers, changes
   modes or moves monitors. Save the current arrangement before a deliberate
   driver switch; verify it afterward. Do not silently repair layout during a run.
5. Measure the same process **scope**, not the same number of PIDs. Include all
   relevant driver helpers for each product. Record the renderer/player and
   WindowServer separately. A driver-only result excludes shifted system work;
   selected PIDs are not automatically a complete process family.
6. Panel quality and stability are gating results. Lower CPU with blurry output,
   missing frames or a black screen is not automatically better. Publish a
   tradeoff table until the evidence supports a narrower conclusion.

## Read-only Rust recorder

```sh
cargo build --release -p dockcap-lab --bin performance_bench
cargo build --release -p dockcap-gui --example motion_probe
target/release/dockcap list
```

Use `rustdisplay`, `displaylink`, `linklite`, `oizys` or `neolink` only with the
corresponding driver on the same dock. For other hardware, record `native`, `instantview`, `j5create`,
`sidecar` or `luna` and summarize each setup separately. The comparator rejects
cross-driver comparisons across those hardware paths. A same-dock label still
requires the operator to confirm the actual connection and mode.

Inspect the current driver/helper PIDs using Activity Monitor or a process list.
Use fresh IDs, not the examples from an earlier connection. A controlled scene
can run under either driver:

```sh
target/release/examples/motion_probe DISPLAY_ID --benchmark --scene motion --seconds 180
# Also: --scene scroll, text, or detail
```

This opens only its own window on the explicit active, unmirrored display with a
known UUID. It does not claim USB or create/configure a display. Keep its window
size and visibility identical. The default without `--benchmark` retains the
older restriction to the Rust-owned TV. The moving scenes use the display's
presentation loop; they are not a fixed-FPS video decoder test.

After warm-up, record the active driver and all applicable helpers:

```sh
target/release/performance_bench record \
  --driver rustdisplay --driver-version BUILD_OR_BINARY_SHA256 \
  --case native1080p60 --workload motion-probe-motion \
  --environment 'same Mac/dock/cable/power/HDR/picture-mode/topology' \
  --scope driver-and-required-helpers \
  --transport-mode 1920x1080@60 --display DISPLAY_ID \
  --pid DRIVER_PID --pid HELPER_PID \
  --seconds 60 --output rustdisplay-motion-01.json
```

Omit an inapplicable helper argument. `--driver displaylink` labels the equivalent
DisplayLink run; `--driver native` labels a selected native-video process scope.
Driver labels describe the caller's selection; they do not independently prove
which software owns a panel. Use the same case, workload, environment, scope,
transport declaration, duration, interval and actual scaling for both sides.

```sh
target/release/performance_bench summarize rustdisplay-motion-01.json
target/release/performance_bench compare rustdisplay-motion-01.json displaylink-motion-01.json
```

The report records executable paths, process creation identity and executable
UUIDs. Schema2 preserves raw libproc Mach CPU ticks and the native clock timebase;
the summary converts the counter difference to nanoseconds once, then divides
by actual elapsed time. An independent `getrusage` cross-check covers Apple
silicon clock conversion. Schema1 CPU results are invalid and rejected.
CPU usage is reported with this convention:
**100% means one logical CPU**, so multi-threaded work may exceed 100%. RSS and
physical footprint are separate native counters. Reported peaks are the largest
**sampled sum**, not a process-family high-water mark or deduplicated private
memory. Memory falling is preserved as a negative change. No forced GC is used.

Process identity changes, disappearance, query failures or topology changes
invalidate the run and retain partial evidence. A process missing at initial
admission fails before measurement. Output uses create-new semantics and never
overwrites an earlier result. An interrupted recorder leaves an incomplete
marker; an orderly failed run stores its samples and failure reason. Comparisons
refuse incomplete/unknown or mismatched conditions, including mode/scaling.
Matching labels still require honest human verification of content and hardware.

Limits: 16 selected PIDs, 10,000 samples, durations up to 24 hours, interval
250–60,000ms (default 1,000ms), 64MiB input report budget. Choose `--interval-ms
10000` for a 24-hour trend. Permissions can prevent querying another user's
process; report that coverage gap rather than assuming zero cost.

## What requires a separate instrument

The recorder leaves physical FPS, input-to-photon latency, energy and panel
fidelity explicitly unmeasured. Our driver USB counters and the visual fixture's
UI callback counts are diagnostics, not substitute measurements. A screenshot of
the macOS virtual source does not include dock decoding or monitor processing.

For cadence/latency, film a visible changing counter at a known camera frame
rate, retain the original video, count repeated/skipped states and report the
camera's timing precision and rolling-shutter limitations. Use enough events
for p95 claims. For colour-detail comparisons, use the same camera settings and
viewing geometry; photographs alone are not calibrated RGB/PSNR measurements.
Use an external power meter for system energy, or label any OS estimate as such.

## Publishing results

Use **RustDisplay Bench** and the [existing brand guide](brand.md). Every result
needs driver/build versions, full conditions, process coverage, raw data,
repetition count, measurement method and limitations. Record unmeasured fields
as unknown. Do not use a “DisplayLink certified” badge or imply vendor endorsement.
Review raw paths and hardware identifiers before publishing. A passing offline
encoder soak and a working native menu are not physical reconnect proof.

## Matched 4K60 HiDPI motion

On December 16, 2026, we ran the same moving gradient and bar on one
Gigabyte M28U connected over DisplayPort to a Dell Universal Hybrid Video
Dock (`17e9:6013`). All three drivers used a 1920×1080 desktop with a
3840×2160 backing surface at 60 Hz. That is four times the backing pixels
of the [1080p60 test](#matched-1080p60-motion). A viewer confirmed visible
motion on the physical monitor under each driver.

- [LinkLite 0.3.21](https://github.com/matthewrball/linklite/releases/tag/v0.3.21)
  used the signed, notarized release. We verified the disk image against
  the SHA-256 digest published with the release. The driver selected the
  M28U’s preferred timing. We measured the LinkLite process.
- RustDisplay used the worker from `e1ab4d7`, Quality, 1920×1080 HiDPI,
  Chroma Detail and damage updates. We measured RustDisplay and
  RustDisplay-USB together. The driver automatically retried a late dock
  reply before the first warm-up.
- For Synaptics DisplayLink Manager 18.0.13, we measured DisplayLinkUserAgent
  and DisplayLinkXpcService. FileVaultDetector had exited before recording.
  The root-owned DisplayLinkPrivilegedHelper could not be measured.

### Measurements

We ran each driver three times in the order shown. The chart takes the
median of the run averages for CPU and the median of sampled peaks for
memory. CPU is a percentage of one logical core and can exceed 100%.
Peak physical footprint and peak resident memory (RSS) are separate
macOS counters, both in MiB. The renderer is the test app and is excluded
from driver totals.

| Run | Driver CPU % | Footprint | RSS | Renderer CPU % | Renderer footprint | Renderer RSS | UI callbacks/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| linklite-1 | 147.82 | 126.33 | 254.34 | 6.22 | 286.42 | 79.56 | 59.85 |
| linklite-2 | 153.44 | 128.27 | 201.36 | 6.77 | 280.28 | 63.73 | 59.92 |
| linklite-3 | 140.29 | 125.86 | 180.58 | 6.88 | 279.49 | 61.83 | 59.08 |
| rustdisplay-1 | 140.10 | 69.94 | 196.44 | 6.93 | 300.89 | 65.30 | 58.58 |
| rustdisplay-2 | 138.49 | 70.69 | 189.91 | 6.98 | 290.49 | 78.69 | 59.72 |
| rustdisplay-3 | 138.98 | 74.25 | 188.28 | 7.17 | 285.13 | 56.78 | 58.81 |
| displaylink-1 | 20.44 | 349.25 | 173.92 | 7.49 | 275.31 | 55.50 | 62.22 |
| displaylink-2 | 20.74 | 352.66 | 167.36 | 7.32 | 284.61 | 78.61 | 66.38 |
| displaylink-3 | 19.25 | 354.71 | 172.94 | 5.81 | 281.20 | 85.12 | 60.05 |

[Download the anonymized counters](bench/4k60-hidpi.csv). The columns and
calculation are the same as in the [1080p60 test](#conditions-and-exclusions).

### What matched

- Mac16,8 on AC power, macOS build 26B131. The built-in display was primary
  at 120 Hz. The Acer stayed to its right at 1080p165 and the Gigabyte to
  its left. Synaptics initially mirrored the built-in display
  with the Gigabyte set to 144 Hz.
  We disabled mirroring and selected 60 Hz before starting the workload.
- Same release binary of `motion_probe --benchmark --scene motion --seconds 95`.
  The 1824×936-point window content occupied 3648×1872 pixels at 2× in
  the same position. Each run started with 31 seconds of warm-up, then
  recorded 60 seconds at roughly one-second intervals.
- The recorder checked the declared mode, display configuration, environment,
  process scope and duration. We also checked executable names and window
  geometry against each run’s logs.
- UI callbacks/s counts application paints between the 35- and 90-second
  progress reports. These rates can exceed 60 when a window repaints more
  than once per refresh. The count does not measure unique frames, latency or the
  monitor’s physical frame rate. We did not instrument the cable, image
  quality, GPU time, WindowServer, power consumption or HDR.
- The order was grouped by driver. Background activity and thermals varied.
  A short offline Oizys test overlapped part of LinkLite’s second sample.
  We kept all measured runs.

### Additional compatibility tests

The following observations apply to this Dell dock and the named builds.
We did not modify product identifiers, flash firmware or substitute a
software-generated monitor identity for a physical connection.

| Project | Test | Result on this dock |
| --- | --- | --- |
| [LinkLite](https://github.com/matthewrball/linklite/tree/ace4917) | Dock probe, standalone 1080p example and 4K desktop | The probe read the M28U’s 384-byte EDID on connector 1. The separate `lightup` example accepted the 1080p mode, then stopped on an out-of-bounds index in `scanout.rs`. The release app produced visible motion at 4K. Only the release app appears in the chart. |
| [Oizys 0.4.1](https://github.com/MenuuTUX/Oizys/tree/f9400e2) | Native CLI probe and driver profile lookup | The probe recognized a Ridge adapter. Its [USB session](https://github.com/MenuuTUX/Oizys/blob/f9400e2/Sources/OizysCore/usb_session.c) and [mode profile](https://github.com/MenuuTUX/Oizys/blob/f9400e2/Sources/OizysCore/dl3.c) require product `6000`. The profile lookup returned no match for `6013`. |
| [Neolink](https://github.com/GrowlyX/neolink/tree/985710b) | USB enumeration and direct monitor read | The USB interface opened. Its [EDID request](https://github.com/GrowlyX/neolink/blob/985710b/crates/neolink-core/src/transport.rs) timed out waiting for a reply header. We called `Transport::edid()` directly because the CLI can fall back to a synthetic display. No desktop was verified. |


## Matched 1080p60 motion

![Two drivers using 1080p60 at 1×](../assets/bench/1080p60-motion.svg)

On December 16, 2026, we tested **RustDisplay `e1ab4d7`** (Efficiency,
Chroma Detail, damage updates) and **Synaptics DisplayLink Manager 18.0.13**.
The [six runs](bench/1080p60-motion.csv) appear in measurement order.
All three Synaptics runs preceded the three RustDisplay runs. Other
development tests took place between measurements, so time and temperature
may have affected the result.

Each run included 30 seconds of warm-up and 60 seconds of measurement.
We sampled approximately once per second. CPU is the average percentage
of one logical core. Memory values are sampled peaks in MiB. The chart
shows the median for each driver and excludes the renderer.

| Run | Driver CPU % | Footprint | RSS | Renderer CPU % | Renderer footprint | Renderer RSS | UI callbacks/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| synaptics-1 | 11.03 | 253.35 | 122.33 | 5.37 | 230.61 | 94.78 | 59.32 |
| synaptics-2 | 8.95 | 224.03 | 94.91 | 5.26 | 228.61 | 79.72 | 47.51 |
| synaptics-3 | 8.98 | 177.56 | 118.28 | 5.28 | 228.97 | 79.39 | 49.06 |
| rustdisplay-1 | 33.46 | 37.85 | 121.95 | 4.94 | 230.44 | 92.11 | 59.99 |
| rustdisplay-2 | 33.74 | 38.58 | 119.70 | 5.03 | 227.74 | 90.72 | 60.00 |
| rustdisplay-3 | 33.56 | 39.00 | 121.75 | 5.04 | 229.53 | 90.81 | 59.88 |

The test app painted at different rates across drivers. UI callbacks
are approximate rates over the 35–90 second progress samples. They count
application paints, which can differ from both unique frames and physical
scanout. These runs cannot establish equal throughput or visual fidelity.

We discarded one warm-up before recording because the package had reused
a cached binary. We rebuilt in a clean directory, verified the installed
worker’s checksum and restarted the driver. It retried a delayed dock
response before recording.

### Conditions and exclusions

- Same Mac16,8 on AC power, macOS build 26B131, Dell `17e9:6013` dock,
  DisplayPort cable and Gigabyte M28U. Both drivers reported 1920×1080 logical and
  backing sizes at 60 Hz. The declared transport was 1080p60. We did not
  instrument the cable, colour output, HDR state or panel refresh.
- The built-in screen was primary at 120 Hz. The Acer stayed to the right
  at 1080p165 and the Gigabyte to the left. A two-screen interval between
  runs was excluded. We verified the three-screen layout before resuming.
- Same release build of `motion_probe --benchmark --scene motion --seconds 95`
  in an 1824×936 content area at 1×. Background activity, window visibility
  and thermals were not locked. The recorder accepted all six condition sets.
- We measured RustDisplay and RustDisplay-USB. For Synaptics we measured
  DisplayLinkUserAgent, DisplayLinkXpcService and FileVaultDetector.
  macOS denied access to the
  root-owned DisplayLinkPrivilegedHelper. Although the recorder scope label
  was `driver-and-required-helpers`, coverage is limited to these user processes.
  WindowServer, GPU time and power are excluded.
- The CSV contains elapsed time, aggregate CPU tick deltas, clock ratio and
  summed memory counters per scope without process or hardware identifiers.
  For each run and scope, divide the last tick delta by elapsed seconds,
  multiply by the clock numerator divided by the denominator, then divide by
  10 million for CPU percent. Use the maximum bytes per memory column divided
  by 1,048,576 for MiB. Take the median across three runs per driver.
- RustDisplay worker SHA-256 `086427d3dfa26ed51f043ee0d98cdc7690b7b037fe838654cda39df3974bb08c`.
  Fixture SHA-256 `f847f487fc3929f98f7bda60108319761a8010eaa4efa6e0121652ac1961d5ea`.

## First exploratory session · 2026-10-16

The shared gradient was physically visible under both drivers. The initial
correctly clocked Rust run used logical 2304x1296 / backing 4608x2592; DisplayLink
17.0.24 selected logical 1920x1080 / backing 3840x2160. DisplayLink also selected 60 Hz
for the Acer, which returned to 165 Hz after quitting it. The comparator refused
these runs: **those runs are not a valid head-to-head comparison**. Each is one
main-process-only observation, not whole-product/system cost or an overall score.
The first two schema 1 CPU reports were invalidated because Mach ticks had been
mislabelled as nanoseconds. Original files remain preserved; schema 2 stores the
clock and raw ticks and passes an independent getrusage cross-check.

The preferred Rust 4K60 / logical 2304x1296 session and all three original positions
were restored afterward, before the TV-only comparison below. A TV-only comparison avoids the secondary-screen mode
change before testing the two-display case separately. Long sessions, repeated
reconnect/wake trials and instrumented panel cadence/latency have not run as part
of this initial session. Raw artifacts remain local in the external research
directory and require review before any public results release.

## First matched-input TV-only observation · 2026-10-16

After disconnecting the Acer, both runs reported native 3840x2160@60, a 1920x1080
HiDPI workspace, 3840x2160 backing pixels and the same MacBook display mode.
The Rust comparator accepted the recorded conditions. The same release fixture
binary generated the motion scene, with 30 seconds warm-up and 60 seconds measured
per driver. Each driver has **one repeat**, Rust first; this is exploratory.

| Main-process metric | RustDisplay | DisplayLink Manager 17.0.24 |
| --- | ---: | ---: |
| Average CPU, 100%=one logical core |291.88%|27.35%|
| CPU seconds over the measured minute |175.15|16.41|
| Sampled peak RSS |168.38 MiB|197.38 MiB|
| Sampled peak macOS footprint |59.25 MiB|310.53 MiB|
| Footprint end minus start |-3.66 MiB|-0.77 MiB|

In this single generated-motion pass, Rust's selected main process used more CPU
and had a lower reported footprint. This identifies full-motion CPU work as a
Rust optimization target. It does **not** establish total product/system memory
savings, equal output cadence/quality, an absence of leaks, energy savings or an
overall winner. DisplayLink's extra XPC/FileVault/privileged helpers, Rust's paused
menu app, WindowServer and the renderer are excluded from these main-process
numbers. Power, HDR, thermal state and unrelated background work were not
independently controlled. Physical FPS, latency and panel fidelity are unmeasured.

Local raw artifacts: `benchmark-tv-only-rust-motion-01.json`,
`benchmark-tv-only-displaylink-motion-01.json`, both fixture logs, and
`benchmark-tv-only-comparison.md` in the external analysis directory. Raw Mach
CPU ticks and their 125/3 timebase are retained. Rust binary SHA-256:
`7cb220198c4cda66f9c7a9bd6c98c870a6900775a37fb959ec75635d0e4be097`.
Fixture binary SHA-256:
`e774e774c0ddacabe2a6643deb4c07b40bbfd95d563e2413a570f8b757ad71ed`.
These local artifacts have not been published as a public benchmark release.

The user confirmed the moving gradient was visible on the TV during the TV-only
DisplayLink pass. DisplayLink was then quit through its own Settings and
confirmation controls, and Rust resumed native 4K60 at the preferred logical
2304x1296 size. After the user reconnected the Acer, a fresh display inventory
verified all three saved positions: Mac at (0,0), Acer at (1512,0) and 165 Hz,
and the TV at (-2304,-509) and 60 Hz. This restored without a driver restart or
manual rearrangement. The native inventory verifies detection and placement;
it does not measure physical presentation quality or frame rate.
