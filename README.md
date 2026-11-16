# RustDisplay

![RustDisplay](assets/brand/rustdisplay-wordmark.svg)

**More screen. Written in Rust.**

RustDisplay is an experimental, independent USB display driver for macOS. It
creates an extended desktop, captures it with ScreenCaptureKit and streams it to
a compatible DisplayLink dock. The driver, codecs, lifecycle management and
native AppKit menu bar are written in Rust using bindings to macOS APIs.

[MIT licensed](LICENSE) · [Getting started](docs/usage.md) ·
[Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md)

## Current support

Physical output has been tested on **one Dell Universal Hybrid dock
(`17e9:6013`) with a Gigabyte M28U**, on Apple silicon running macOS 26.
This is a development baseline, not a general compatibility list.

| Capability | Current status |
| --- | --- |
| Native 3840×2160 at 60 Hz | Working desktop and video; preferred image-quality mode |
| 2560×1440 at 120 Hz | User-confirmed smooth output; 120 unique frames/s not established |
| HiDPI scaling | Configurable logical desktop size, independent of output resolution |
| Saved arrangement | Restores positions for an exactly matched screen topology |
| Native menu bar | Start, Stop, Retry, mode selection and logs; managed startup confirmed |
| Reconnect and long sessions | Retry supervision implemented; broader physical validation pending |
| Image compression | Lossy; hardware-compatible lossless RGB remains unresolved |

4K120 is not supported. Windows and Linux desktop drivers are not implemented.
The standalone codec can be tested without macOS or a dock. Other docks,
sleep/wake, cold startup and unattended operation need separate verification.

## Performance

A recent native-4K60 video run averaged **59.4 acknowledged updates/s over
60 seconds**, with one-second reporting windows ranging from **52.1 to 60.8**.
USB acknowledgements are transport observations, not measurements of unique
physical panel frames. Occasional stalls remain.

A separate corrected CPU sample measured about **193% of one CPU core**, or
roughly two cores, for the driver and menu combined. CPU efficiency remains
an active area of work. Memory varies with the workload; these short tests do
not establish long-session leak safety. Neither result is a controlled
comparison against the vendor driver.

See [performance measurements](docs/encoder-performance.md) for workloads,
measurement corrections, resource bounds and verification limits. Experimental
packers remain opt-in; the default keeps the measured faster implementation.

## Build and run

You need Rust and Apple's command-line build tools on macOS. From this workspace:

```sh
cargo build --release --locked -p dockcap-cli -p dockcap-menubar
cargo run --release --locked -p dockcap-menubar
```

Close DisplayLink Manager and other standalone RustDisplay drivers first. The
menu app finds `dockcap` beside its executable and manages one compatible dock
selected by serial number. It remembers the selected mode and matched layout.
Keep the app open for retry supervision; no login item or launch agent is added.

**Screen Recording permission is required.** The native app checks permission
on launch and Start and, when it is missing, opens **System Settings → Privacy & Security
→ Screen & System Audio Recording** for you. Turn RustDisplay on, then use Quit & Reopen
if offered.
Development commands may require permission for their terminal instead.

To launch the menu paused:

```sh
cargo run --release --locked -p dockcap-menubar -- --paused
```

To build a macOS application and installers:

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
