# RustDisplay

![RustDisplay](assets/brand/rustdisplay-wordmark.svg)

**More screen. Written in Rust.**

RustDisplay is an experimental, independent USB display driver for macOS. It
creates an extended desktop, captures it with ScreenCaptureKit and streams it to
a compatible DisplayLink dock. The driver, codecs, lifecycle management and
native AppKit menu bar are written in Rust using bindings to macOS APIs.

[Latest download](https://github.com/pradelgorithm/RustDisplay/releases/latest) · [Changelog](CHANGELOG.md) · [Getting started](docs/usage.md) ·
[Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md) · [CI and releases](CONTRIBUTING.md#automated-checks)

## Install on macOS

The Automatic and Efficiency presets and row-major comparisons are in source builds after
v0.2.0. The v0.2.0 download includes Quality and Smooth.

The packaged download targets Apple silicon and macOS 13 or later. The app uses
an ad hoc signature. The installer is unsigned and the release is unnotarized.
Gatekeeper may block downloaded builds. You can also [build from source](#build-and-run).

Quit the previous copy and DisplayLink Manager. Use the DMG to put
**RustDisplay.app** in a stable Applications folder, or use the PKG to install
in `/Applications`. Keep one active copy. Open it and look for **RD** in the
menu bar. If Screen Recording access is missing, choose **RD → Screen Recording
Access…**. Launch and Start only check existing access.

In Activity Monitor, select **All Processes** and search for **RustDisplay**.
**RustDisplay** manages the menu. **RustDisplay-USB** handles capture,
encoding and USB while the driver is active. The Memory tab shows both
processes separately. Cargo builds still appear as `dockcap-menubar` and `dockcap`.

## Current support

Physical output has been tested on **one Dell Universal Hybrid dock
(`17e9:6013`) with a Gigabyte M28U**, on Apple silicon running macOS 26.
This is a development baseline, not a general compatibility list.

| Capability | Current status |
| --- | --- |
| 1920×1080 at 60 Hz | First choice on compatible 16:9 displays with Automatic. Efficiency locks this mode. |
| Native 3840×2160 at 60 Hz | Working desktop and video; preferred image-quality mode |
| 2560×1440 at 120 Hz | User-confirmed smooth output; 120 unique frames/s not established |
| HiDPI scaling | Configurable logical desktop size, independent of output resolution |
| Saved arrangements | Automatic restore on matching screens, row alignment, reverse order and two favorites |
| Native menu bar | Start, Stop, Retry, mode selection and logs; managed startup confirmed |
| Reconnect and long sessions | Retry supervision implemented; broader physical validation pending |
| Image compression | Lossy; hardware-compatible lossless RGB remains unresolved |

4K120 is not supported. Windows and Linux desktop drivers are not implemented.
The standalone codec can be tested without macOS or a dock. Other docks,
sleep/wake, cold startup and unattended operation need separate verification.

## How the codec works

RustDisplay uses the dock's **lossy Ridge/Wide codec**. The same portable
Rust implementation powers the driver and the offline benchmarks. The menu
uses `chroma-detail` for finer color quantization and `damage` for incremental
delivery. The standalone CLI defaults to `balanced` and full frames. Automatic, Quality,
Smooth and Efficiency choose display timing independently of the codec.

1. **Find changes.** ScreenCaptureKit supplies BGRA pixels and changed areas.
   The encoder checks candidate 64×16 tiles against cached pixels. It verifies
   the first eight eligible reports and periodically compares the whole frame.
   Missing or invalid reports and capture gaps trigger full scans. A detected
   omission disables hints and forces a keyframe. An unreported change between
   checks may remain stale until a later scan.
2. **Encode tiles.** Sixteen 8×8 blocks per tile go through a color transform,
   integer Haar transform and quantization. SIMD processes eight blocks at a
   time. Compile-time tables pack signed coefficients into the dock's bitstream.
   Uniform tiles use an equivalent shortcut. Only strips exceeding 4,062 bytes
   undergo bounded extra reduction of AC detail to fit a record.
3. **Deliver updates.** Changed tiles expand to the dock's 4×4 tile regions.
   The driver carries changes through three logical submissions and advances
   its record of delivered content only after USB completion. A per-output pool
   reuses up to 32 transfer buffers of 64 KiB each.

See the [codec library](crates/dockcap-codec/README.md), [image fidelity
notes](docs/image-fidelity.md) and [decoder table investigation](docs/codec-rea-18.md).
The wider codebooks found during analysis remain research candidates.

## Performance

### RustDisplay vs. Synaptics DisplayLink Manager

[![1080p60 motion. RustDisplay CPU fell from 47.89% to 33.56%. DisplayLink Manager used 8.98%.](assets/bench/1080p60-motion.svg)](docs/benchmarks.md#matched-1080p60-motion)

On the same Mac, Dell dock and Gigabyte M28U, the new encoder reduced
RustDisplay’s median CPU use by **30%**. The test app painted about 60 times
per second with the new encoder, 60 with the previous build and 49 with Synaptics.

RustDisplay still used **3.7× the CPU** of DisplayLink Manager and had
an **83% smaller sampled peak footprint** in this test. RustDisplay’s peak
resident memory rose from 86 to 122 MiB while its footprint stayed near
39 MiB. The optimized build ran last. We did not measure physical frame
rate, GPU load or whole-system energy.

[All nine runs and exclusions](docs/benchmarks.md#matched-1080p60-motion) ·
[Anonymized counters](docs/bench/1080p60-motion.csv) ·
[Earlier 4K test](docs/benchmarks.md#first-matched-input-tv-only-observation--2026-10-16)

### Encoder performance

When macOS cannot identify changed areas reliably, the encoder checks every
pixel. On a synthetic 4K desktop with a moving stripe, reading those pixels in
screen order cut median process CPU time by **44–47%**. The benchmark used
about 4–6 MiB more peak RSS. See [full-scan results](docs/encoder-performance.md#row-major-comparisons).

On a synthetic 4K desktop with a moving 64-pixel stripe, median preparation
time fell from **3.04 to 0.38 ms** with Balanced and **2.95 to 0.40 ms** with
Chroma Detail. All 350 updates in the verification run matched full-scan
output byte for byte. These offline tests use generated change reports.
Full-screen motion showed no consistent improvement.

An earlier live 4K60 video run averaged **59.4 USB-acknowledged updates/s**
over 60 seconds. USB completion cannot establish how many unique frames the
panel displayed. See [benchmarks and caveats](docs/encoder-performance.md)
and [memory limits](docs/memory-lifecycle.md).

## Other Mac display options

Three independent projects also target DisplayLink hardware. We have no
measurements for them on this Dell dock.

| Project | Published evidence | Why it stays out of the chart |
| --- | --- | --- |
| [LinkLite](https://github.com/matthewrball/linklite#compatibility) | [Two 4K displays](https://github.com/matthewrball/linklite/blob/main/docs/BENCHMARK.md) on a different dock | Its authors list Dell DL-6xxx docks as uncertified. |
| [Oizys](https://github.com/MenuuTUX/Oizys) | [Two 1080p60 displays](https://github.com/MenuuTUX/Oizys/blob/main/Documentation/Performance-2026-08-30.md) connected by HDMI to an ACASIS DS-0602 | The adapter, Mac and number of USB-driven displays differ. |
| [Neolink](https://github.com/GrowlyX/neolink) | Display arrangement, virtual screens and experimental USB transport | Its authors report that the transport still needs hardware validation. |

The five options below change the adapter, display or connection. Their
results belong in separate hardware tests. The [recorder](docs/benchmarks.md#read-only-rust-recorder)
accepts each option as a separate label.

| Option | What you need | Where the desktop appears |
| --- | --- | --- |
| [Native Mac video](https://support.apple.com/en-us/102555) | A free video output within the Mac model's display limit | An external monitor connected directly over HDMI or USB-C video |
| [Silicon Motion InstantView](https://kb.plugable.com/question/1255476) | A compatible USB graphics adapter such as the Plugable UGA-DP-S | A DisplayPort monitor |
| [j5create JUA365](https://info.j5create.com/products/jua365) | The USB adapter and its macOS driver | HDMI monitors |
| [Apple Sidecar](https://support.apple.com/en-us/102597) | A compatible iPad and Mac using the same Apple Account | The iPad screen |
| [Luna Display](https://support.astropad.com/en/articles/11835382-computer-to-mac-mode-use-your-mac-as-a-second-display) | A Luna device on the primary computer and a second Mac | The second Mac's display |

## Build and run

You need Rust and Apple's command-line build tools on macOS. Run these commands from the workspace root.

```sh
cargo build --release --locked -p dockcap-cli -p dockcap-menubar
cargo run --release --locked -p dockcap-menubar
```

Close DisplayLink Manager and other standalone RustDisplay drivers first. The
Cargo-built menu finds `dockcap` beside its executable and manages one compatible dock
selected by serial number. It can find one monitor automatically or let you choose
one of two dock outputs.

New menu installs start on **Automatic**. This prefers one pixel per point at
1080p60 on compatible 16:9 panels and falls back to Quality for other shapes
or missing timings. Saved presets and favorites keep their settings.
**Efficiency** requires advertised 1080p60 support. It processes one quarter
of the pixels of 4K. On a 4K panel, the monitor
scales the image and text may look softer.

For sharper text on a 4K display, choose **Quality → Desktop Size → 1920×1080 · HiDPI**.
The desktop has the same working area while macOS renders four times as many
pixels. The current 8-bit BGRA capture and Ridge video path has no verified
HDR output. **Desktop Size** remembers HiDPI or native scaling per monitor and
includes it in favorites. Preview supported sizes offline with
`dockcap displaylink edid monitor.bin`.
The menu remembers the selected output, preset and matched layout. See [arrangements and
favorites](docs/usage.md#arrangements-and-favorites) for the menu controls.
Keep the app open for retry supervision; no login item or launch agent is added.

**Screen Recording permission is required to stream a desktop.** Launch and
Start only check existing access. If access is missing, use **RD → Screen
Recording Access…** in the copy you intend to keep. Enable it in macOS and
reopen that same copy. Keep DisplayLink Manager closed for driver use.
Arrangement and favorites are available with the RustDisplay driver stopped.
Development commands may require permission for their terminal instead.

To launch the menu paused, pass `--paused`.

```sh
cargo run --release --locked -p dockcap-menubar -- --paused
```

The macOS packaging script requires `rsvg-convert` and produces an app, DMG and PKG.

```sh
./scripts/package-macos.sh
# dist/RustDisplay.app
```

Move the app to a stable Applications location before granting permission.
Local builds use ad-hoc signing; changing the signed app may require authorization
again. Developer ID signing and notarization are configurable. See
[usage and packaging](docs/usage.md) for the complete flow and explicit CLI trials.

## Project layout

| Crate | Responsibility |
| --- | --- |
| `dockcap-codec` | Portable compression, profiles and diagnostic reconstruction |
| `dockcap` | Capture, virtual displays, layout, wire protocol and USB resources |
| `dockcap-manager` | Dock discovery, owned driver processes, retries and bounded logs |
| `dockcap-menubar` | Native macOS menu bar |
| `dockcap-cli` | Diagnostics and explicit driver commands |
| `dockcap-gui` | Desktop capture interface |
| `dockcap-lab` | Offline comparisons, profiling and lifecycle experiments |

The driver and laboratory share one codec implementation. Synchronous and
asynchronous video delivery share a bounded transfer ledger and completion
commit path. Platform handles stay outside the portable codec.

Cargo packages and commands retain their `dockcap` names. Settings remain under
`~/Library/Application Support/Dock Capture` for compatibility with earlier builds.

## Development

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Interactive capture tests are ignored by default. Offline tests do not establish
physical output or compatibility with another dock. For changes intended to
preserve image quality, compare encoded bytes as well as timing and memory.
See [contributing](CONTRIBUTING.md) for hardware reports and ownership rules.

## Documentation

- [Usage](docs/usage.md): permissions, commands, modes and packaging.
- [Architecture](docs/architecture.md): boundaries and resource ownership.
- [Codec library](crates/dockcap-codec/README.md): the portable Rust implementation.
- [Image fidelity](docs/image-fidelity.md): scaling and compression tradeoffs.
- [Memory lifecycle](docs/memory-lifecycle.md): bounds, cleanup and test scope.
- [Benchmarks](docs/benchmarks.md): reproducible comparison methodology.
- [Protocol notes](docs/displaylink-protocol.md) and [evidence](docs/displaylink-evidence.json): compatibility findings and provenance.
- [Brand guide](docs/brand.md): the small RustDisplay identity system.

## License and independence

RustDisplay's code and original brand assets use the [MIT license](LICENSE).
Dependencies and reference materials retain their own licenses and attribution.
Vendor binaries, firmware, private logs and analysis projects are not release
assets. Protocol provenance is retained in the technical documentation.

RustDisplay is an independent project, unaffiliated with hardware vendors.
Third-party product names identify compatibility and are not RustDisplay branding.
