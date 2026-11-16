# RustDisplay usage and implementation notes

[Back to RustDisplay](../README.md). The Cargo package and CLI names remain
`dockcap`; the application name is RustDisplay.

Experimental Rust capture and DisplayLink desktop driver for macOS. The project
creates an independent desktop, captures it with ScreenCaptureKit and sends it
to a compatible dock without running DisplayLink Manager. Native macOS APIs
are accessed through Rust bindings; codec and protocol logic are Rust.

## Current capability

| Area | Status |
| --- | --- |
| Display discovery, capture, preview and diagnostics | Implemented; identity and unknown metadata remain explicit |
| Native DisplayLink authentication, downstream EDID and Ridge video | Desktop output confirmed on one Dell Universal Hybrid dock and Gigabyte M28U |
| 4K60 | Preferred tested setup: user confirms clearly sharper image and acceptable motion; no sustained 60-unique-frame guarantee |
| 1440p120 | User-confirmed clean, smooth desktop and video after pacing changes; no guarantee of 120 unique frames per second |
| Comfortable HiDPI desktop | Supported independently of physical transport size; scaling can reduce detail |
| Saved monitor arrangement | Exact-topology identity matching, atomic storage and backups |
| Higher colour-detail profile | Experimental; visible and smooth in one trial, with no clear user-observed sharpness gain |
| Lossless raw/RLE commands | Offline byte preservation only; complete RGB/Ridge hardware compatibility unverified |
| Native menu bar and automatic reconnection | Implemented while the menu app is open for one serial-pinned Dell 17e9:6013; status item visible by user confirmation; managed startup and cable reconnect pending |
| 4K120 | Not enabled; exceeds reconstructed Ridge timing limits |

The menu manager can restart its owned standalone driver after discovery and
cleanup; the CLI alone does not reconnect automatically. No login item or launch
agent is installed. USB completion counts do not measure panel scanout. Broad dock compatibility, reliable first
cold startup, sleep/wake and unattended long sessions require more validation.

## Workspace design

- `crates/dockcap`: capture/platform resources, pure codec profiles, frame
  preparation, authenticated sessions and USB ownership.
- `crates/dockcap-cli`: explicit diagnostics and driver commands.
- `crates/dockcap-gui`: display list, preview and diagnostics interface.
- `crates/dockcap-lab`: offline codec comparison, CPU benchmarks and encoder soak.
- `crates/dockcap-manager`: bounded driver-process supervision, identity selection,
  persisted settings and log ownership.
- `crates/dockcap-menubar`: native AppKit menu bar and event loop, written in Rust.

[Architecture](architecture.md) defines ownership and dependency boundaries.
Codec experiments share fixture and metric definitions. Profiles remain immutable
for an encoder/cache lifetime, and the same profile configures the dock decoder.
Unsupported formats are not selectable as working hardware codecs.

## Protocol evidence and quality

[Protocol notes](displaylink-protocol.md), [evidence index](displaylink-evidence.json),
[image fidelity](image-fidelity.md), [compression research](compression-research.md)
and [memory lifecycle](memory-lifecycle.md) distinguish source observations,
offline models and user-confirmed hardware output. Current Ridge profiles are
lossy. A compatible exact-RGB output path remains unresolved.

Research binaries, firmware, decompiler projects and external reference source
are not release assets. Local evidence paths in the working research ledger may
not exist on another machine; release curation must preserve provenance without
bundling vendor artifacts. This workspace uses the MIT license; dependency
licenses remain their own.

## What software cannot fix

A passive USB-C or HDMI adapter that needs DisplayPort Alt Mode will not work on a dock port that
carries no DisplayPort lanes, and no application can change that. DisplayLink only drives the
dock's own video outputs (or a DisplayLink-based adapter). `dockcap diag` reports this situation:
the adapter appears as a USB Billboard device, and the connected USB-C port lists no `DisplayPort`
transport. A direct Mac port with DisplayPort, or one of the dock's video outputs, is the fix. DisplayLink
Manager normally supplies the dock's own outputs. The experimental Rust driver
now drives a user-verified extended desktop independently while Manager is closed;
reliable cold-start, automatic reconnect, performance and broader compatibility
validation are still pending.

## Dock edge cases

| Situation | Covered by | Real hardware |
| --- | --- | --- |
| HDMI plus USB-C outputs both captured, panel excluded | `dock_scenarios` | 1 external checked |
| Two identical monitors (no serial, no UUID, even equal unit numbers) | `topology`, `dock_scenarios` | no |
| Dock unplug and replug, ids change | `dock_scenarios`, GUI `--demo` | no |
| Hot-plug event storm causes one reconcile | `schedule`, `dock_scenarios` | no |
| Display not ready at first, retried with backoff and a cap | `policy`, `dock_scenarios` | no |
| Mirrored pair captures only the source | `topology`, `dock_scenarios` | no |
| Wake from sleep without an event (periodic resync) | `schedule`, `dock_scenarios` | no |
| Mode change restarts only that display | `supervisor`, `dock_scenarios` | no |
| Lid closed, panel leaves, externals untouched | `dock_scenarios` | no |
| Session refuses to stop is retained, not dropped | `supervisor`, `dock_scenarios` | no |
| Adapter lands on a port without DisplayPort | `diag` (from a real reading) | yes |
| Rotated display reports swapped pixel size | `topology` | no |
| Three or more simultaneous outputs | `dock_scenarios` (fake) | no |

"Covered by" means a unit or scenario test against a simulator with a fake clock. "Real hardware"
means observed on an actual machine; only the rows marked yes were.

## Use

```text
cargo run -p dockcap-cli -- list
cargo run -p dockcap-cli -- diag                 # exit 1 when there is a warning
cargo run -p dockcap-cli -- diag --watch 120     # prints every change; stops when a new display appears
cargo run -p dockcap-cli -- watch 30
cargo run -p dockcap-cli -- capture --seconds 10 # external displays; --all, --display ID
cargo run -p dockcap-gui                         # the window
cargo run -p dockcap-gui -- --demo               # simulated dock, nothing captured
```

`capture` and the window's Start button need Screen Recording permission for the app that runs
them. Without it, start fails with a message that says so.

## Codec lab and explicit hardware trial

```text
cargo run --release -p dockcap-lab --bin codec_compare -- --iterations 200
cargo run --release -p dockcap-lab --bin byte_codec_fidelity
cargo run --release -p dockcap-lab --bin encode_bench -- --profile balanced 2560 1440 desktop 60 cached-full-motion
cargo run --release -p dockcap-lab --bin encode_bench -- --profile chroma-detail 2560 1440 desktop 60 cached-full-motion
```

The comparison uses identical input pixels and reports modeled RGB error,
encoded bytes and cold/warm CPU timings. The diagnostic inverse is not verified
firmware behavior. Choose candidates using correctness, latency, bandwidth and
memory measurements; synthetic results do not determine a universal winner.

After closing DisplayLink Manager, inspect `dockcap displaylink usb` and use
its current registry ID. A deliberate hardware experiment is:

```text
cargo run --release -p dockcap-cli -- displaylink drive REGISTRY_ID 1 --seconds 0 --fps 120 --refresh 120 --hidpi-width 2304 --updates damage --codec-profile chroma-detail
```

This creates a real virtual display and programs an advertised monitor timing.
For the preferred native 4K60 setup, replace both 120 values with 60.
Connector, refresh and workspace size must fit the attached monitor. Press Enter
to stop; select `--codec-profile balanced` on the next start to restore the
validated table. The new profile is still lossy and stays opt-in. The command
restores an exact saved arrangement where available; it does not run a personal
monitor-reconfiguration example.

## Native menu bar

`RustDisplay.app` launches the Rust AppKit menu controller. It supervises one
owned CLI child while the app is open; no Swift or Objective-C implementation
source is required. Start, Stop, Retry, 4K60 / 1440p120 mode selection and Open Logs
are available from the menu. The managed recipe uses connector 1, logical width 2304,
changed-region delivery and the experimental `chroma-detail` profile.

For a paused start that does not discover or claim a dock:

```text
cargo build --release -p dockcap-cli -p dockcap-menubar
cargo run --release -p dockcap-menubar -- --paused
```

The default driver is `dockcap` beside the menu executable. Settings and bounded
rotating logs live in `~/Library/Application Support/Dock Capture/manager`.
The legacy storage directory is retained for compatibility with saved settings
and display arrangements; renaming the app does not migrate these files.
The initial managed start pins the sole compatible Dell's nonempty serial;
reconnect uses that serial with a freshly discovered registry ID. Multiple docks,
missing identity or a changed serial refuse new admission. Unknown discovery
preserves an existing child. A busy external driver is left alone and retried
with backoff; close DisplayLink Manager yourself before starting this driver.

“USB ready” requires a versioned event after the child's first completed capture
transfer. It is not physical panel proof. The selected mode persists; quitting
waits for owned driver cleanup. No login item, launch agent or installation at
login is configured.

At the 2026-10-16 permission-recovery checkpoint, the installed app at
`~/Applications/RustDisplay.app` appeared as RustDisplay in Screen Recording
settings with permission enabled. It launched an owned driver child, which
submitted and completed frames and received heartbeat acknowledgements. macOS
reported all three displays at the saved positions. The user confirmed that the TV desktop returned and pointer/window movement
worked. Cable reconnect after this recovery remains a separate, unverified check. A visible menu or an accepted USB transfer is not proof of a working panel.

On launch or an explicit Start action, the native app checks Screen Recording
access and asks macOS to register a permission request when needed. Enable
RustDisplay under System Settings → Privacy & Security → Screen & System Audio
Recording, then use Quit & Reopen if offered. Automatic driver retries do not
request permission. Development commands may require permission for their host
terminal; a new app identity does not inherit that permission. Keep DisplayLink
Manager and other standalone Rust driver instances closed during a managed trial.

## Packaging

```text
./scripts/package-macos.sh        # dist/RustDisplay.app, RustDisplay-<v>.dmg, RustDisplay-<v>.pkg
```

With no configuration the artifacts are ad-hoc signed and run on the Mac that built them. To ship
to other people, set `SIGN_IDENTITY` (Developer ID Application), `INSTALLER_IDENTITY` (Developer
ID Installer) and `NOTARY_PROFILE` (a `notarytool store-credentials` profile); the script then
signs with the hardened runtime, notarizes and staples. Set `BUNDLE_ID` to your own reverse-DNS id.

The default RustDisplay identity is `local.rustdisplay.app`, separate from the
legacy `local.dockcapture.app`. These identities distinguish RustDisplay from older Dock
Capture bundles when granting permission or using Quit & Reopen. Keep the app at
a stable installed location, such as `~/Applications/RustDisplay.app`. Existing manager
preferences and saved layouts keep their original data directory. Authorize the
RustDisplay entry after migrating; the legacy permission does not identify it.

- Packaging needs `rsvg-convert` (`brew install librsvg`) to render the app icon from
  `assets/brand/rustdisplay-icon.svg`; the app itself stays Rust-only.
- The build is arm64 only unless the x86_64 Rust target is installed
  (`rustup target add x86_64-apple-darwin`), in which case it produces a universal binary.
- Screen Recording permission is tied to the app's identity. An ad-hoc signature changes with
  every build, so macOS may ask again after a rebuild; a stable Developer ID avoids that.
- The files carry a `com.apple.provenance` attribute that macOS applies and this environment
  could not remove. It does not affect the signature; extraction restores it as a normal attribute.

## Ownership guarantees

- A pixel buffer is locked read-only for exactly one `FrameSink::frame` call and unlocked by a guard.
- `FrameSink::end` runs exactly once per session, including when the system stops the stream and
  when a running session is dropped.
- A stop that times out or fails returns the session in `StopFailure`; it is never dropped while
  the stream may still be running.
- The reconfiguration callback state is freed only after CoreGraphics confirms the callback was
  removed; if removal fails it is retained instead of risking a use-after-free.
- Damage that cannot be parsed is reported as the whole frame, never as no damage.
- Every IOKit object is released by a guard.

## Tests

```text
cargo test --workspace                                         # unit/scenario tests; live capture tests are ignored
cargo test -p dockcap --test live_capture -- --ignored         # real displays, needs permission
cargo clippy --workspace --all-targets -- -D warnings
```

## Known limits

- Hardware results come from one machine (macOS 26, Apple silicon), a Dell dock,
  Gigabyte M28U and Acer display. This does not establish compatibility with other docks.
  The declared minimum, macOS 13, is untested.
- Built and tested with Rust 1.99.1 and eframe 0.37.
- A paired 60-cycle/9,000-update offline soak reduced allocation/reallocation calls
  by 20.3% with the same checksum and no additional retained warm bytes/blocks.
  It did not show a speed or process-memory-footprint gain. Bounded soaks and
  native observations do not prove arbitrary-length leak-free sessions; see
  [memory lifecycle](memory-lifecycle.md).
- ScreenCaptureKit delivers frames only when content changes, so a static screen yields about
  0 fps after the first frame.
- USB-C port state comes from a registry class that is not public API; where it is not found the
  result is reported as unknown, not as "no ports".
- Dirty rectangles are parsed as `CGRect` dictionary representations; if a future OS changes the
  shape, frames fall back to full-frame damage.
- Native cleanup failures may retain their owner for retry; process memory and
  framework allocations are not covered by a blanket leak-free guarantee.


## Capture cadence

The library uses `CaptureConfig::frame_rate`: `FrameRate::Capped(n)` selects a
positive capture limit, and `FrameRate::DisplayRefresh` follows the source
refresh rate. This replaces the earlier `CaptureConfig::fps` field. Invalid caps
fail before discovery or stream allocation instead of silently becoming1fps.
Ordinary capture defaults to a60fps cap. The standalone dock driver follows its
owned virtual display when `--fps` matches the selected timing's rounded refresh;
lower requested rates keep an explicit cap. Physical timing and capture policy
remain separate, and idle frames are not counted as new delivered updates.


The protocol capture adapter is `displaylink::sink::CaptureSink`, paired with
`SinkHandle`. These replace the earlier `DisplayLinkSink` and generic `Handle`
names; no duplicate compatibility implementation or alias is retained. Saved
settings paths and USB/protocol identifiers keep their existing meanings.
