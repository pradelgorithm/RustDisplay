# RustDisplay changelog

## [0.3.0](https://github.com/pradelgorithm/RustDisplay/releases/tag/v0.3.0) · 2026-12-17

### Display modes and CPU use

- New menu installations default to **Automatic**. It prefers 1080p60 on
  compatible 16:9 displays and falls back to Quality. Select **Efficiency**
  to require 1080p60 or **Quality** for a 4K HiDPI desktop. Existing presets
  are preserved.
- The encoder uses up to three workers at 1080p and compares large textured
  frames in row order. In a local offline gradient test, median user CPU time
  for 120 frames fell from 0.74 to 0.57 seconds. Median preparation time per
  frame rose from 1.12 to 1.46 ms. See the [encoder measurements](https://github.com/pradelgorithm/RustDisplay/blob/v0.3.0/docs/encoder-performance.md).
- Compare RustDisplay, Synaptics DisplayLink Manager and LinkLite on the
  [same Dell dock and Gigabyte M28U](https://github.com/pradelgorithm/RustDisplay/blob/v0.3.0/docs/benchmarks.md#matched-4k60-hidpi-motion).
  Synaptics used the least CPU. RustDisplay had the smallest peak physical footprint.

### Installation and upgrades

Quit RustDisplay before upgrading. The **PKG** replaces the app in
`/Applications` if present. Otherwise it installs or replaces the app in
`~/Applications`. If you already have both copies, keep one first.
For a manual upgrade with the **DMG**, drag the app to its existing folder
and choose **Replace**. Settings and layouts stay in place. macOS may ask
for Screen Recording permission again. **RD!** in the menu bar indicates
that this build needs access, even if a previous approval still appears
enabled in Settings.

This experimental build targets Apple silicon on macOS 13 or later.
The app is ad hoc signed, the PKG is unsigned and neither download is
notarized. Gatekeeper may block installation. GitHub Actions now publishes
SHA256SUMS and build provenance alongside both installers.

## [0.2.0](https://github.com/pradelgorithm/RustDisplay/releases/tag/v0.2.0) · 2026-12-16

### Displays and controls

- Select a dock output automatically or pin output 0 or 1. Reconnect Display
  restarts the managed video session after a signal loss.
- Save a desktop size per monitor. Align or reverse a row of screens and
  save two favorites with positions, supported refresh rates and scaling.
- Match a monitor across connections using its EDID identity when a usable
  serial is present. Avoid creating a duplicate virtual desktop for a panel
  already driven over a native DisplayPort path.
- Find the packaged menu and worker in Activity Monitor by searching for
  **RustDisplay**. The processes are **RustDisplay** and **RustDisplay-USB**.
- Launch and Start check existing Screen Recording access. Only the explicit
  **Screen Recording Access…** action requests permission or opens Settings.

### Codec and transport

- Narrow exact tile comparisons using validated ScreenCaptureKit change
  reports. Full scans cover startup, gaps, uncertain metadata and periodic
  checks. A detected missed change triggers a keyframe and disables hints.
- Accelerate Ridge/Wide compression with eight-lane SIMD, compact coefficient
  tables, inline storage for short strips and direct frame assembly.
- Reduce AC detail only when a strip exceeds the dock's 4,062-byte limit.
  Both Balanced and Chroma Detail remain lossy.
- Reuse completed USB buffers within a bounded per-connector pool. Preserve
  short-write checks, cancellation ownership and acknowledgment ordering.
- Add offline EDID mode previews, codec table analysis and reproducible
  changed-region benchmarks.

### Validation and limits

A synthetic moving stripe at 4K took about 0.4 ms per update at the median,
down from about 3 ms. All 350 verification updates matched the full-scan
encoder byte for byte. Full-screen motion results were mixed. Benchmarks
exclude real capture and USB delivery. Incorrect partial damage reports can
leave stale pixels between checks. Physical compatibility remains limited
to the tested Dell dock and Gigabyte M28U setup.

### Installation

This experimental release targets Apple silicon and macOS 13 or later.
Choose the DMG for drag-and-drop installation or the PKG for `/Applications`.
The app is ad hoc signed, the PKG is unsigned and neither download is
notarized. Gatekeeper may block installation. SHA256SUMS contains both
download checksums. Source builds are documented in the README.

Quit older copies before switching. Saved settings stay in the existing
Dock Capture support directory. macOS may require a fresh Screen Recording
grant when an ad hoc signature changes.
