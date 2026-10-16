# Contributing to RustDisplay

RustDisplay is experimental Rust software. The working hardware baseline is one
Dell `17e9:6013` dock with a Gigabyte M28U on Apple silicon/macOS. Source portability,
successful USB transfers and visible monitor output are different claims.

## Choose the owner of your change

| Work | Owner | Verification |
| --- | --- | --- |
| Colour transform, compression, quantization, diagnostic inverse | `dockcap-codec` | Offline byte/coefficient goldens, extremes, malformed input and budgets |
| Wire records, decoder arm, frame cache and acknowledgement debt | `dockcap::displaylink` | Protocol fixtures, bounded queue/cache tests, then explicit hardware trials |
| Capture, displays, USB handles, platform scheduling | Platform adapters in `dockcap` | Native resource cleanup and physical output on that OS |
| Process retries and child ownership | `dockcap-manager` | Lifecycle tests; unknown identity must not admit a new child |
| Menus and native UI | `dockcap-menubar` / `dockcap-gui` | UI and permission checks on the target OS |
| Algorithm comparisons, allocation/CPU measurements | `dockcap-lab` | Equivalent inputs, retained conditions and explicit scope |

Keep algorithms in one Rust implementation. Pass borrowed pixel data into the
codec; do not add macOS/Windows handles, capture permissions or USB I/O there.
The existing driver codec path re-exports `dockcap-codec` for API compatibility.
Do not duplicate it for another operating system or add a generic codec/plugin
registry before there is a second proven implementation that needs one.

## Working offline

No dock, vendor application or Screen Recording permission is needed for:

```sh
cargo test -p dockcap-codec --locked
cargo test -p dockcap-lab --lib --locked
cargo run --release -p dockcap-lab --bin codec_compare
cargo run --release -p dockcap-lab --bin byte_codec_fidelity
```

Run affected driver tests and the workspace checks for changes that cross the
crate boundary:

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
```

Interactive tests stay ignored unless a deliberate hardware test is requested.
Preserve the user's current display arrangement and an owned recovery path.

## Another operating system or dongle

Windows and Linux desktop drivers are not implemented. The standalone codec
crate provides a reusable starting point, not a complete driver. An OS port
needs capture and display provisioning, USB discovery/claim/transfer cleanup,
permissions, scheduling and shutdown integration. Reuse the codec, wire facts
and completion semantics; implement platform resource ownership at the adapter.
Verify licensing and ABI requirements of any system driver used by that port.

A new dongle needs its own observed USB identity, protocol family, endpoints,
capability selection and decoder initialization. A brand name, matching USB
vendor or available video connector is insufficient. Other USB video products
may use an entirely different protocol. Keep unknown capabilities explicit and
do not select an experimental format automatically.

Include these details in a compatibility report:

- Dock model, USB VID/PID, firmware version if observed, connection/link speed,
  OS version/architecture, monitor model, connector and selected mode.
- Exact command, RustDisplay revision and settings; whether vendor software
  prepared the device or a cold start was tested.
- Observed output, timing of failure, and a bounded relevant log excerpt.
  Distinguish USB completion, visible output and instrumented presentation rate.
- Recovery result and whether layout, sleep/wake, reconnect and sustained use
  were actually tested. Label untested cases rather than filling in guesses.

Serial numbers and local paths can identify a user's setup. Review shared
reports and replace personal identifiers explicitly; do not upload private logs
or screenshots without checking their contents.

## Decoder and performance experiments

A format is usable only after connecting its device capability/selection path,
decoder setup, pixel representation and wire framing. A function present in a
multi-device vendor binary is a research lead, not hardware support. A host
diagnostic inverse is not proof of firmware rounding or exact RGB output.

For an optimization that should preserve output, retain a scalar/reference
implementation or independent goldens and compare actual encoded bytes, including
signed rounding, extremes and edge tiles. Bound allocations, incomplete updates,
in-flight buffers and cleanup. Separate CPU work from USB and physical scanout;
report CPU time, latency percentiles, peak memory and bandwidth for equal
resolution, refresh, scaling, profile and workload. Faster encoding must not
silently reduce quality, frame rate or recovery guarantees.

The bounded prefix-offset packer is available only through the opt-in
`experimental-prefix-packing` feature, forwarded by `dockcap-lab`. It currently
measures slower than the default. Benchmark JSON reports the codec-owned
`packing` identity; preserve that field and executable digests in comparisons.
Test both default and feature-enabled configurations before changing either
kernel. See [encoder performance](docs/encoder-performance.md) for isolated build
commands and interpretation of diagnostic epoch reclamation in heap probes.

## Source publication

The project's code is MIT-licensed; dependencies and research inputs keep their
own licenses. Retain protocol provenance and distinguish independent
implementations from copied code. Vendor binaries, firmware, disassembly,
decompiler projects, personal layouts, screenshots and private session logs are
not source release assets. Review the actual selected files before publication.
All packages remain `publish = false`; this does not prevent publishing a source
repository, and no registry package or repository is published by these checks.
