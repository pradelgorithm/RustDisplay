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
| 1080p60 | First choice on compatible 16:9 displays. Capture and transport use 1920×1080 at one pixel per point. |
| 4K60 | User confirms clearly sharper image and acceptable motion; no sustained 60-unique-frame guarantee |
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
| Monitor already driven natively by macOS (same EDID serial), dock offers it too | `Identity::same_panel`, manager `native_output` | registry read only: one live sink parsed |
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

To compare a local binary with the current Ridge tables offline, run
`cargo run --release -p dockcap-lab --bin codec_scan -- FILE`. The
[REA investigation](codec-rea-18.md) explains the match offsets and
the limits of static evidence.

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

To preview both presets from a saved binary EDID, run the following command.
It works offline without claiming a dock, creating a display or requesting
Screen Recording access.

```text
cargo run --release -p dockcap-cli -- displaylink edid monitor.bin
```

For a hardware trial, close DisplayLink Manager and run
`dockcap displaylink usb` to find the current registry ID.

```text
cargo run --release -p dockcap-cli -- displaylink drive REGISTRY_ID auto --seconds 0 --preset quality --updates damage
```

This creates a real virtual display and programs the dock. Press Enter to
stop. Use `--preset smooth` to favor motion or `--preset efficiency` for 1080p60. For manual control, omit
`--preset` and choose the timing, scaling and capture rate explicitly, for
example `--refresh 120 --fps 120 --hidpi-width 2304` on the tested M28U.
The CLI rejects a preset combined with a manual mode offset, refresh rate,
frame rate or logical width. Manual settings must match the panel.

## Native menu bar

`RustDisplay.app` supervises one driver while the app is open. The menu
shows the active monitor name, output index and selected physical timing
when the driver reports its display identity. The managed driver uses
changed-region delivery and the experimental `chroma-detail` profile.

| Menu choice | How the driver selects the timing |
| --- | --- |
| Automatic · Prefer 1080p60 | Default for new menu installs. Use Efficiency when advertised on a 16:9 display, otherwise Quality. |
| Quality · Prefer resolution | Favor a preferred desktop resolution with a refresh rate near 60 Hz. Capture is capped at 60 fps. |
| Smooth · Prefer refresh rate | Favor higher refresh up to 120 Hz while preserving aspect ratio. Break ties in favor of more pixels. Capture is capped at 120 fps. |
| Efficiency · 1080p at 60 Hz | Use 1920×1080, one desktop point per pixel, with 60 Hz output and capture. |

Existing presets and favorites are retained. Use `--preset auto` to apply the
same selection in the standalone driver. When a panel has only the supported
1080p60 video code and no usable detailed timings, Automatic can still use it.

Efficiency requires an advertised progressive 1080p60 detailed timing or CTA
video code 16. Desktop Size is disabled in Efficiency and for Automatic at 1920×1080. Saved HiDPI
preferences remain available when you switch back. If the panel lacks this
mode, choose Quality or Smooth. The monitor scales the 1080p signal to its
physical pixels. Choosing a 1920×1080 HiDPI workspace under Quality still sends
a 4K signal on the M28U. Choose it for sharper text at the cost of a larger
backing buffer. The driver captures 8-bit BGRA. HDR metadata and output
through the dock have yet to be verified, so the menu offers no HDR switch.

Quality and Smooth require supported detailed timings in the monitor's EDID.
Rates of at least 50 Hz take priority over cinema timings. If the only
usable timing is 75 Hz, both presets use that timing. Capture never exceeds
the rounded output rate. With Desktop Size set to Automatic, both presets preserve the 2304×1296 HiDPI workspace
on the tested 4K M28U. Lower-resolution panels normally use native points.
A high-resolution panel uses scaled points only when the aspect ratio,
selected timing and backing memory budget allow it.

### Desktop size

While RustDisplay is driving an identified monitor, open **RD → Desktop Size**.
A smaller point count makes text and controls larger. The output resolution
and refresh rate stay with the Quality or Smooth preset. Changing the size
briefly reconnects the virtual display.

| M28U preset | Output | Available HiDPI desktops | Native |
| --- | --- | --- | --- |
| Efficiency | 1080p at 60 Hz | None | 1920×1080 |
| Quality | 4K at 60 Hz | 1920×1080, 2304×1296, 2560×1440, 3008×1692 | 3840×2160 |
| Smooth | 1440p at 120 Hz | 1600×900, 1920×1080, 2304×1296 | 2560×1440 |

These are offline results from the saved panel EDID. Check another panel with
`dockcap displaylink edid monitor.bin`. The menu keeps the output aspect ratio
in whole points and limits the 2× backing frame to 128 MiB. Higher point
counts can increase rendering cost.

RustDisplay remembers the choice by monitor identity in `desktop-sizes.json`.
If a preset cannot use that size, **Automatic (temporary)** keeps the saved
choice for when it fits again. Choosing **Automatic** clears the override
for this monitor. **Native** uses one point per output pixel.

### Paused start

For a paused start that does not discover or claim a dock:

```text
cargo build --release -p dockcap-cli -p dockcap-menubar
cargo run --release -p dockcap-menubar -- --paused
```

Search for **RustDisplay** under All Processes in Activity Monitor. The
packaged menu runs as `RustDisplay` and launches `RustDisplay-USB` when
streaming. Cargo builds use `dockcap-menubar` and `dockcap` respectively.
Both resolve the worker beside the menu executable. The packaged app retains
the old executable names as relative links for scripts.

To check a specific installed copy without starting the driver or requesting
permission, use Launch Services with `--check-access`. Adjust the app path
if you installed it under `/Applications`.

```sh
result="$(mktemp)"
open -n -g --stdout "$result" "$HOME/Applications/RustDisplay.app" --args --check-access
for attempt in 1 2 3 4 5; do
    [ -s "$result" ] && break
    sleep 1
done
if [ -s "$result" ]; then
    cat "$result"
else
    echo "No access result received" >&2
fi
rm "$result"
```

Settings and bounded
rotating logs live in `~/Library/Application Support/Dock Capture/manager`.
The legacy storage directory is retained for compatibility with saved settings
and display arrangements; renaming the app does not migrate these files.
**Dock Output · Automatic** checks both dock outputs on start or reconnect.
An empty output can add several seconds to startup. If two monitors are
connected to the dock, choose **Dock Output 0** or **Dock Output 1**.
These are driver indices. They may differ from the labels on the dock.
An explicit selection stays on that output even if only the other output
is occupied. Choose Automatic again to follow a single monitor across ports.
The choice is saved separately in `dock-output.json`. Changing it restarts
a running driver. RustDisplay drives one dock monitor at a time. Directly
attached macOS displays can remain active alongside it.

While streaming, RustDisplay also checks whether the dock still detects
a monitor on the active output. After a four-second startup delay it samples
the connector every 1.5 seconds. Two consecutive explicit absence replies
end the current stream, allowing the menu to retry discovery. A missing
reply or an EDID handler that is still busy does not count as an unplug.
Short cable changes can fall between checks. If the monitor is still
detected but reports **No Signal**, choose **Reconnect Display** to retrain
the output. The check cannot confirm a picture on the panel.

RustDisplay hashes manufacturer, model and a usable EDID serial to identify
the panel. It prefers the text descriptor and falls back to the
[base EDID numeric serial](https://github.com/torvalds/linux/blob/master/include/drm/drm_edid.h).
It ignores common placeholder values. The resulting virtual serial
stays the same when the USB registry ID, dock port or mode changes. macOS
can still assign a new temporary display ID. Monitors lacking a usable serial
keep the more conservative dock, connector and EDID identity. Duplicate
manufacturer serials can be ambiguous. The driver refuses a virtual serial
already in use. A previous automatic layout for this exact dock and EDID
can be restored from either port if the old layouts agree. Older profiles
remain on disk.

The initial managed start pins the sole compatible Dell's nonempty serial;
reconnect uses that serial with a freshly discovered registry ID. Multiple docks,
missing identity or a changed serial refuse new admission. Unknown discovery
preserves an existing child. A busy external driver is left alone and retried
with backoff; close DisplayLink Manager yourself before starting this driver.

“USB ready” requires a versioned event after the child's first completed capture
transfer. If the monitor still reports no signal, choose **Reconnect Display**.
This briefly removes the virtual desktop, waits for the owned driver to exit,
then rechecks the pinned dock and starts a new session in the selected mode.
With no driver running, **Retry Connection** skips the current retry delay.
An idle desktop with no changing pixels does not trigger a restart.

In macOS Displays, the virtual desktop uses the connected monitor's EDID
product name when available, such as **M28U (RustDisplay)**. Otherwise the
name remains **RustDisplay** followed by the output number. The label does
not affect saved arrangements or confirm that the panel is showing a picture.
The selected mode persists. Quitting waits for owned driver cleanup. No login item, launch agent or installation at
login is configured.

### Arrangements and favorites

Open **RD → Arrange Displays…** to go to macOS Displays settings. Use **Arrange**
there to drag the screens or choose a different main display. **Align in a Row**
tiles the screens from left to right with their top edges aligned. **Reverse
Display Order** reverses that row. Both keep the current main display at the
origin. Stacked screens with equal horizontal origins need manual arrangement.

1. Arrange the screens and set the desired refresh rates.
2. Choose **Save Favorite A** or **Save Favorite B**. These snapshots are
   independent of the automatic last-used layout. **Replace** keeps the previous
   file as a backup in the manager folder.
3. Choose **Apply Favorite A** or **Apply Favorite B** to restore the layout
   and available fixed external refresh rates at the same resolution and scaling.
   The built-in refresh rate is left alone. For a managed RustDisplay session
   the favorite includes the preset and per-monitor desktop size. Older managed
   favorites use Automatic. Changing either setting briefly
   disconnects the virtual display. The app rechecks the new session before
   applying positions and waits up to one minute. A failed layout restore may
   leave the newly selected mode active.

Arrangement and favorites stay available while waiting for a disconnected dock.
The menu also works in **--paused** mode with macOS or DisplayLink Manager
driving the monitors. Leave the RustDisplay driver stopped in that case.
Favorites require the same driver, screens and logical sizes as when saved.
A preset change can restore the managed screen’s logical size. The app checks
the entire arrangement again after reconnecting.
Mirrored or ambiguous displays cannot be rearranged with these commands.
The app never applies a favorite just because a monitor was connected.

At the 2026-10-16 permission-recovery checkpoint, the installed app at
`~/Applications/RustDisplay.app` appeared as RustDisplay in Screen Recording
settings with permission enabled. It launched an owned driver child, which
submitted and completed frames and received heartbeat acknowledgements. macOS
reported all three displays at the saved positions. The user confirmed that the TV desktop returned and pointer/window movement
worked. Cable reconnect after this recovery remains a separate, unverified check. A visible menu or an accepted USB transfer is not proof of a working panel.

Launch and **Start** check whether DisplayLink Manager is running before
checking Screen Recording permission. With the vendor app open, RustDisplay
leaves the driver stopped and keeps layout controls available. The check
looks for the vendor app itself. Its background XPC helper may stay running.
Quit DisplayLink Manager and select **Start** to switch drivers.

Launch, Start and retries never request permission or open Settings. Use
**Screen Recording Access…** to request access explicitly. When Settings
already shows an enabled RustDisplay, check which copy is open. Two ad-hoc
builds can have the same name and bundle ID but different signing requirements.
Keep the approved copy in a stable location. A new signed identity can require
a separate grant. Development commands may require permission for their host
terminal.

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
