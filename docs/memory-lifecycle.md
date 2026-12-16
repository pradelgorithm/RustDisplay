# Memory ownership and long sessions

The Rust driver uses deterministic ownership and reference counting; it has no
tracing garbage collector. Keep stable caches allocated for reuse. Releasing an
allocation does not require the system allocator or macOS to immediately reduce
RSS, so retained allocation counts, process footprint and RSS answer different
questions. Do not periodically force cache clearing or shrink buffers per frame.

## Boundaries

- Capture borrows locked CVPixelBuffer pixels only until the sink returns. The
  lock guard unlocks on normal return and panic. Planar buffers are rejected;
  packed stride times height must fit the native allocation and isize::MAX
  before a Rust slice is constructed.
- Each native frame and error callback has its own Objective-C autorelease pool.
  Temporary native objects are drained at callback exit, including unwind.
  Retained native owners and owned encoded Rust bytes have separate lifetimes.
- Sink delivery and end share one mutex. A callback that arrives after end
  cannot deliver another frame to retired sink resources.
- ScreenCaptureKit queue depth defaults to3 and is clamped to its supported3..8
  range. At2560x1440 BGRA, three unpadded frames alone are about42.2MiB.
  Native IOSurface, compositor and HiDPI backing memory are additional.
- Encoded strip/pixel caches have an admission budget (live64MiB), including
  slot/debt metadata and worst-case encoded payloads. Geometry changes reset
  the owning cache. No capture-buffer borrow survives synchronous worker work.
  In the tiled cache, uniform 64×16 tiles keep a single BGRA value, including
  alpha. A varying tile uses 4096 source bytes. On large textured desktops,
  damage mode can instead reserve the same 4096 bytes per tile in a single
  row-major pixel buffer. It retains that buffer until geometry changes or
  the session ends, even if the desktop subsequently becomes flat. The cache charges encoded buffer capacity,
  including spare bytes. The admission check still reserves worst-case space
  for every tile so motion cannot exhaust a previously admitted shadow.
  Strips up to 62 bytes live inside the slot. The larger slot is included
  in admission even when the strip needs a separate heap buffer.
- Per geometry the damage encoder owns two byte ledgers, one change flag
  per tile and one selection flag per 4×4 region. At 3840×2160 these cost
  3 × 8100 + 510 = 24,810 bytes inside the cache budget. Only a matching
  acknowledgment swaps the staged ledger into the committed position.
  Overlapping refreshes write only the change flags and computational cache.
  A stale revision cannot use a later refresh's flags. Geometry changes
  discard the scratch arrays and require a new keyframe. A capture hint
  borrows the existing change mask before exact comparison overwrites it.
  The encoder retains no metadata array or reference to the capture frame.
- A lazy owned Rayon pool retains at most eight workers with 2MiB requested
  stacks each plus native/runtime overhead, separate from the codec cache cap.
  Reconfiguration and drop retire the pool and join every admitted worker.
  Idle cached frames submit no new pool work.
- The damage encoder can retain one completed output allocation for reuse,
  separate from the codec cache cap. Only an acknowledged immutable token can
  return it; the next builder owns it exclusively. Geometry changes discard it,
  and a smaller output budget rejects inherited capacity above that limit.
  After eight successive acknowledged or idle observations below one quarter
  utilization, scratch buffers larger than 1 MiB are retired. No timer wakes
  an idle driver to do this. A full frame that cannot fit even its minimum
  headers and coefficient fields fails before ordinary frame preparation.
  This bound never applies to partial updates.
- The async video path admits one frame per connector, with up to 32
  outstanding 64 KiB chunks. Synchronous work has eight outstanding chunks
  at most. A connector lazily recycles buffers returned by its own endpoint.
  Free and submitted payload capacities together stay within 2 MiB, separate
  from the immutable encoded frame and codec cache. A quiet connection can
  retain that burst capacity. Eight consecutive successful frames of eight
  chunks or fewer trim the free pool to 512 KiB. Reuse still copies bytes
  from the frame. FIFO byte counts determine the expected final tail and
  outstanding count. A short or failed completion cannot acknowledge a frame.
- Native endpoint cancellation retains buffers and interface context until
  completion callbacks release them. A callback that never arrives may retain
  resources until process teardown; source review cannot promise otherwise.
- Display changes are coalesced by identity in a bounded mailbox. Overflow
  explicitly asks consumers to refresh topology; it is not a complete event
  history. Layout files and parsed profiles have explicit bounds.
- Failed capture stop returns the session owner for retry. Failed display
  callback unregistration retains its state for retry; freeing it while macOS
  can still call it would be unsafe. Process teardown remains the last resort.

## Reproducible validation

The latest [encoder profiling pass](encoder-performance.md) records lower CPU
time and RSS in offline motion workloads, plus the exact limits of its shorter
post-change lifecycle soak. Historical long-session measurements below predate
that pass and do not validate its native hardware behavior.

`cargo test --workspace --all-targets` covers callback end ordering, native
size arithmetic, display notification storms, cleanup retries and USB completion
errors. The two interactive capture tests remain opt-in.

`cargo run --release -p dockcap-lab --bin encoder_soak -- --cycles 60` checks
production codec lifecycles, full-motion compression, concurrent immutable
prepared-update ownership, dropped refresh tokens, geometry resets and replay.
It does not submit actual USB transfers or exercise ScreenCaptureKit. Inspect
its cold-runtime baseline and per-cycle retained-allocation results separately.
Use `/usr/bin/time -l` for CPU, wall time and maximum resident set size.

Live RSS samples and restricted `leaks` snapshots are retained under
`../displaylink-protocol-analysis/long-session-*`. A bounded short soak is
evidence for the observed workload, not proof of leak freedom across hours,
sleep/wake, disconnects, every native error, or different macOS versions.

## Observed 2026-10-16 validation

The 240-cycle release soak completed36,000 acknowledged updates,33,840
overlapping refreshes,3,600 full-motion refreshes,2,160 abandoned refreshes,
720 geometry rejection/reset pairs and240 owner/token cancellation drops. Every
measured cycle returned to the warmed allocation baseline (zero additional
bytes/blocks). Cold initialization retained112bytes in2blocks, origin unknown;
this is reported separately and not called leak-free. Peak tracked Rust heap
was68,141,078bytes. The process took89.69s wall and177.19s user+3.03s system CPU,
with89,784,320bytes peak RSS. Allocation/reallocation calls totaled25,087,162;
this establishes no measured growth, not negligible allocation churn.

That historical test gate passed185 tests, with 2 interactive capture tests ignored;
formatting, all-target Clippy with warnings denied, and release CLI build passed.
The earlier live driver was sampled49times over240s: detailed values are in
`long-session-baseline-summary.json`. The workload was mostly idle with
intermittent updates; it is not a sustained video stress result. Restricted
leaks scans of that same process both reported288allocations/14,400bytes in
AppIntents/XPC-related objects. Restricted scans cannot establish complete
native leak coverage.

The hardened build was sampled25times over120.2s: RSS ranged
42992–93648KiB and ended at76128KiB. This mixed/mostly-idle sample
does not establish long-duration behavior under continuous video. Restricted
leaks snapshots reported282/14,096bytes then288/14,400bytes in framework/XPC
objects; the difference is not attributed to Rust. Source78 stopped with exit0,
acknowledged USB shutdown, no unreadable/sink/panic counters and successful
fresh-inventory removal. Source79 restored all three exact saved positions and
at that historical checkpoint ran at1440p119.879Hz, logical2304x1296.
This is a dated observation, not the current driver state.


## Allocation reuse comparison, 2026-10-16

Frame-record assembly now reuses its temporary record body and reserves output
before direct record writes, reducing transient allocation and copy work. Two
release encoder soaks used the same `chroma-detail` workload: 60 cycles,
9,000 updates,8,460 overlapping refreshes,900 full-motion refreshes,
540 abandoned refreshes and180 geometry reset pairs. Both produced checksum
`51478711380`.

| Measurement | Before | After |
| --- | ---: | ---: |
| Allocation/reallocation calls | 6,271,994 | 4,996,769 |
| Additional retained warm bytes / blocks | 0 / 0 | 0 / 0 |
| Cold retained bytes / blocks, origin unknown | 112 / 2 | 112 / 2 |
| Peak tracked Rust heap, bytes | 68,173,058 | 68,169,838 |
| Process wall time, seconds | 19.65 | 20.27 |
| User + system CPU time, seconds | 38.00 | 39.04 |
| Peak RSS, bytes | 88,915,968 | 88,981,504 |

Allocation calls fell 20.3%. These non-isolated runs do not establish a speed or
process-memory-footprint improvement; wall/CPU times and peak RSS increased
slightly. The encoder/mock-completion soak excludes USB and native capture
allocations. Zero added warm allocations is not a general leak-freedom claim.
Evidence files are `session-memory-detail-soak-60.json`, its `-time.log`,
`session-memory-record-opt-soak-60.json` and its `.time` file in the external
analysis directory.

## Native menu manager ownership

`dockcap-manager` owns the exact driver `Child`, not a remembered PID. Discovery
has at most one worker and retains at most two compatible candidates, enough to
refuse ambiguous admission. Only the known Dell 17e9:6013 is eligible; a stable
serial is pinned and reconnect uses a fresh registry ID. Enumeration failures
and ambiguous/missing identity are unknown, not proof that an active dock left.
They block admission without stopping an already owned driver.

- A process guard and held file lock prevent concurrent manager ownership before
  shared logs are opened. Mode and serial share one versioned settings file,
  bounded to 4KiB, with atomic replacement and a backup. Malformed settings fail
  closed and preserve the source bytes.
- Child stdout carries the shared versioned lifecycle contract. Lines are bounded
  to 1KiB and only latest state/counters are retained. Stderr is drained in fixed
  chunks to two rotating log files capped at 2MiB each. A logging failure does not
  stop pipe draining and deadlock the child.
- Graceful stop writes Enter once. The manager polls without waiting and permits
  up to 15 seconds before killing only its owned child. New children wait for reap
  and reader completion. Managed CLI stdin EOF also requests graceful cleanup;
  this is separate from standalone interactive behavior.
- Explicit shutdown may wait up to 17 seconds and retains ownership on failure.
  The normal UI Quit path keeps pumping until quiescent. Drop attempts bounded
  shutdown; terminal cleanup failure transfers child, readers, discovery handle
  and locks into one fixed quarantine slot with at most one retained reaper
  worker. Cleanup/admission retries preserve those owners; permanent native
  failure may keep them until process teardown.
- The Rust AppKit menu reuses controls and drains autorelease pools during its
  event loop. This does not establish absence of framework allocations or leaks.

The workspace checkpoint passed 219 tests with 2 interactive capture tests ignored,
plus all-target Clippy. Those results preceded a small AppKit activation-policy
fix. After that fix, the 4 native menu tests, native all-target Clippy with warnings
denied, workspace formatting check and strict deep bundle signature verification
passed. The complete 219-test gate was not rerun as part of those focused checks.
Manager tests use fake child processes and controlled discovery. The paused native
app launch did not exercise a managed dock, and UI automation could not verify
its controls. The user subsequently confirmed the “DC” status item is visible.
Menu actions, managed startup, cable reconnect, sleep/wake and long native
sessions remain unverified. The accepted 4K60 CLI session was preserved during
this work, so its working panel is not proof of the new manager lifecycle.

At the later handoff checkpoint, the previously accepted CLI source 83 stopped
with exit 0, acknowledged dock shutdown, zero unreadable/sink/panic counters and
fresh-inventory absence. The user was asked to select Start from the menu;
a managed startup result had not yet been observed. This validates that CLI's
cleanup, not a completed menu-managed handoff.


## Menu permission handoff and RustDisplay rename

The first actual menu Start attempt failed before USB admission: macOS did not
grant Screen Recording access to the new application context. Its child retried
and exited. The existing standalone driver restored physical output, confirmed
by the user. Source 84 is now active at native 4K60, logical2304x1296; a fresh
public `list` command confirmed the saved three-display positions.

The renamed RustDisplay UI now checks existing capture authorization before
automatic startup or Start. Denial leaves the manager disabled and displays a
permission message rather than creating a child retry loop. This does not prompt
or grant permission. The legacy bundle identifier and settings directory remain
unchanged. The old menu was quit and RustDisplay launched paused; the standalone
driver continues to own the dock. Managed startup and physical reconnect remain
unverified. Focused native tests, workspace Clippy, formatting, and strict deep
bundle signature verification passed after this change.
