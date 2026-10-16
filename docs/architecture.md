# Architecture

The workspace has seven crates: `dockcap-codec` owns platform-independent codec
algorithms, `dockcap` owns capture and display transport,
`dockcap-cli` exposes explicit diagnostic and driver commands, and `dockcap-gui`
owns the desktop interface and its worker. `dockcap-lab` owns offline fixtures,
metrics, comparative benchmarks, read-only process sampling and soak binaries.
Platform-independent encoding can be
tested without opening a USB device or creating a display. `dockcap-manager`
owns an optional driver child; `dockcap-menubar` provides its native AppKit UI
through Rust bindings, with no Swift or Objective-C implementation source.

## Capture and platform resources

In `crates/dockcap/src`, `display.rs`, `capture.rs`, `registry.rs` and
`virtual_display.rs` own macOS API boundaries. CoreGraphics supplies display
metadata; ScreenCaptureKit supplies captured BGRA buffers. Virtual displays use
private CoreGraphics interfaces and require separate availability and lifecycle
checks. A successful API probe does not establish working physical output.

`FrameSink` in `sink.rs` is the capture consumer boundary. The protocol adapter
uses `displaylink::sink::CaptureSink` and its matching `SinkHandle`; the handle
retains pipeline ownership through shutdown and cleanup retry. Its borrowed frame
bytes must not escape the capture callback. `supervisor.rs` owns capture session
reconciliation; `topology.rs`, `policy.rs` and `schedule.rs` supply selection and
restart decisions. `layout.rs` owns saved topology profiles, with macOS reading
and application in `layout/native.rs`.

## Codec and fidelity

`crates/dockcap-codec/src/` owns pure compression representations. It depends
on `std`, `thiserror` and `wide` for integer SIMD, forbids unsafe Rust within
the crate, and has no native framework,
capture, USB, authentication or scheduling dependency. The driver's established
`dockcap::displaylink::codec` API re-exports this crate; the laboratory imports
it directly. There is no second implementation to synchronize.

- `profile.rs` defines `RidgeProfile::Balanced` and `ChromaDetail`. The profile is
  immutable for an encoder lifetime and supplies coordinated encoder quantization
  and decoder configuration. Changing profiles requires rebuilding the encoder
  and its cache and configuring the matching decoder.
- `haar.rs` and `haar/` own the Ridge transform, quantization, strip entropy
  encoding and offline diagnostic reconstruction.
  The production front end processes eight independent blocks per vector with
  bounded 16-bit arithmetic. Diagnostic coefficients remain 32-bit. The same
  private transform owns wire order for both; scalar references are test-only.
  AC packing also has a compile-time `experimental-prefix-packing` alternative
  for laboratory comparisons. Token lookup, quantization, stream ownership and
  framing remain shared. The default three-token packer stays selected because
  the measured prefix-offset variants were slower. `haar::PACKING_NAME` owns the
  build-selection identity used by benchmark output.
- `raw16.rs` and `raw_bytes.rs` own separate offline command formats. Successful
  encode/decode round trips do not establish Dell/Ridge decoder compatibility or
  a complete lossless RGB output path.

The profiles belong to the same Ridge algorithm. There is no codec trait or
generic backend registry: add a new abstraction when a second working consumer
requires it. A byte-preserving format and a lossy RGB codec require different
fidelity claims. Shared offline comparisons must label their input, channel
scope, reconstruction assumptions and hardware verification separately.

## Video framing, cache and completion

`displaylink/video.rs` owns borrowed surface validation, strip caching, bounded
compression workers and wire frame assembly. `video/damage.rs` owns changed
region selection and acknowledgement debt; preparing bytes does not mean the
display received them. `video/arm.rs` assembles the decoder configuration using
the selected codec profile.

The cache belongs to its encoder and profile. Exact source pixels determine
reuse. Frame preparation, USB submission and successful completion remain
distinct states; failures must preserve the need to refresh affected content.

`video/workers.rs` owns a reusable bounded Rayon pool and every worker join
handle. Borrowed encoding work completes before the caller resumes, and dropping
the owner terminates and joins its workers, including partial construction.
The damage owner may recycle one output allocation only after a matching
completion token is acknowledged; it moves that allocation into the next frame
builder and rechecks the caller's output budget. See
[encoder profiling](encoder-performance.md) for measurements and scope.

## Authenticated session and USB

`displaylink/session.rs` owns authentication state, control sequence numbers,
reply matching and periodic control requests. `session/downstream.rs` owns
downstream discovery; `session/video.rs` coordinates video startup, CPU work,
submission, acknowledgement and shutdown.

`displaylink/link.rs` and `link/videobulk.rs` own native transfer resources and
pending completions. Synchronous and asynchronous video transfers share the same
completion ledger; the async path refills a bounded32×64KiB window from one
retained immutable encoded frame. `session/video.rs` commits cache debt, sequence,
replay timing and captured-update counters through one acknowledgement owner,
only after all transfers succeed. `usb.rs` owns device/interface selection. USB buffers stay
owned until completion or successful cleanup, including failure paths. Queue
and cache limits are resource admission rules; they do not imply a target frame
rate. See [memory lifecycle](memory-lifecycle.md) for bounds and verification
limits.

## Application adapters

`crates/dockcap-cli/src/displaylink_cmd.rs` parses DisplayLink operations and
`displaylink_drive.rs` coordinates a driver run, virtual display, capture and
cleanup. The GUI's `app.rs` owns interface state and `worker.rs` owns its work
loop. Neither adapter should reinterpret codec tables or USB completion rules.

`crates/dockcap-manager` owns one serial-pinned Dell selection, fresh discovery,
versioned settings, the exact `Child`, stdin stop requests, output readers and
rotating logs. Discovery runs on a single worker; process replacement waits for
old-child reap and reader completion. Ambiguous identity blocks admission rather
than revoking an existing child owner. `dockcap::driver_event` owns the bounded
JSONL lifecycle contract shared by CLI and manager; Ready requires a completed
capture USB transfer, not a successful spawn or an interpreted human log line.

`crates/dockcap-menubar` owns the AppKit status item, reusable menu controls,
autorelease pools and main-thread event loop. It invokes the manager outside
Objective-C action callbacks. The app must remain open for automatic retries;
no login item or launch agent is configured. Settings synchronization and process
creation can still incur caller-thread OS latency. Native UI interaction and
physical cable-reconnect behavior remain separate checks. Following the
2026-10-16 permission recovery, the user confirmed the RustDisplay status item,
managed startup, visible TV desktop and movement. Later performance revisions
were run through the installed menu's explicit driver override, without replacing
its bundled default or changing its signing identity. Broader reconnect and
unattended lifecycle validation remain pending.

## Source and release boundaries

The MIT license covers this project; dependency licenses remain their own.
Protocol evidence and reference provenance belong in the
[evidence index](displaylink-evidence.json) and
[protocol notes](displaylink-protocol.md). Vendor executables, firmware,
decompiler projects and external reference implementations are research inputs,
not release assets. Build and package outputs remain under ignored `target/`
and `dist/` directories.

This architecture describes ownership, not a portability or release guarantee.
The portable-codec workflow is configured to test on Linux, macOS and Windows;
adding that workflow does not establish that hosted checks have run. Windows
and Linux capture, virtual display and USB driver integrations are not implemented.
See [contributing](../CONTRIBUTING.md) for platform and dongle extension boundaries.
Offline tests do not prove monitor scanout, compatibility with another dock,
private API stability, or absence of native resource leaks. Publishing source
also requires checking the selected files, license provenance and current
claims; adding this document does not publish or validate a binary release.

## Standalone codec extraction validation

The extraction retained one codec implementation and the existing driver import
path. On the Apple Silicon development host, all 225 workspace tests passed,
with two interactive capture tests ignored; all-target workspace Clippy with
warnings denied and formatting passed. The independent codec crate contains 28
of those tests. Its dependency tree contains `thiserror` and its Rust proc-macro
dependencies, with no capture or native framework dependency. Hosted Windows
and Linux checks have not yet run.

The before/after laboratory comparison preserved all 63 deterministic scope,
size, fidelity and collision records after excluding timing fields, and the
byte-command fidelity output. Existing coefficient, wire and decoder-config
goldens also passed. This does not establish a new hardware-decoded format.
See [decoder compatibility](decoder-compatibility.md) for that separate question.

Three alternating paired offline 3840x2160 full-motion preparation runs used
`chroma-detail`, damage updates and 60 warm samples per process. The baseline
source was reconstructed by reversing only the crate extraction in a temporary
copy. Median-of-run measurements were:

| Metric | Before | After |
| --- | ---: | ---: |
| First-frame preparation, median across processes | 12.552 ms | 14.022 ms |
| Warm frame preparation, median | 11.340 ms | 11.364 ms |
| Warm frame preparation, p95 | 14.179 ms | 13.368 ms |
| Process elapsed time | 1.04 s | 1.00 s |
| Process user CPU time | 4.31 s | 4.23 s |
| Process system CPU time | 0.08 s | 0.08 s |
| Process peak RSS | 265.75 MiB | 267.56 MiB |
| Last encoded update | 6,911,344 bytes | 6,911,344 bytes |

These small, non-isolated samples show similar preparation time, not a CPU or
memory improvement. Per-frame preparation excludes USB and capture. Process
costs include fixture creation and teardown; the encoder spawns threads but no
child processes. Build, agent/orchestration costs and agent token usage were
not measured. First-frame values are process-cold rather than machine-cold.
Complete samples, raw process costs, commands and executable digests are retained
in the external `codec-extraction-paired-preparation.json`; comparison outputs
are `codec-extraction-before.json` and `codec-extraction-after.json`. The working
driver was not restarted for this source refactor, and no fresh physical-output
claim is made for the rebuilt source.

## Independent performance measurements

`dockcap-lab/src/performance.rs` owns benchmark report semantics, coverage checks
and CPU clock conversion. The native adapter reads libproc counters and the Mach
timebase; raw ticks and clock provenance remain in schema2 reports. The CLI
selects explicit PIDs and checks topology without controlling a driver. The GUI
motion example supplies the same generated scene to either driver when explicitly
requested with `--benchmark`. Source paint callbacks, USB delivery and physical
panel output remain distinct evidence. See [RustDisplay Bench](benchmarks.md).
