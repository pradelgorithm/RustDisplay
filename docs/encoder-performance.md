# Encoder profiling and CPU optimization

## 1080p motion

The production damage encoder uses at most three workers for surfaces with up
to 2,040 tiles, including 1920×1080. Larger frames retain the eight-worker
limit. A fixed limit for the surface avoids rebuilding the pool when a window
moves. Three workers spent less CPU time than eight in local full-motion
tests, with a small increase in elapsed preparation time.

The encoder copies fully changed bands in row order, quantizes eight positions
at a time and skips transposes when an entire group quantizes to zero.
Compile-time bounds on every profile replace redundant per-lane clamps. The
bit writer looks up the 64 possible coefficient extents and writes three
fields together. The quantization tables and wire format are unchanged.

Seven paired local release runs on Apple silicon, alternating order against
`3c37750`, with the same gradient fixture added to the baseline harness.
Values are medians across runs. Process user CPU includes source updates.
Preparation measures the median elapsed time per frame and excludes capture,
USB and panel presentation. Noise uses fewer frames because of its size.

| 1080p full motion | Warm frames | User CPU before → after | Median preparation before → after |
| --- | ---: | ---: | ---: |
| Gradient | 120 | 0.74 → 0.57 s | 1.119 → 1.457 ms |
| Desktop | 120 | 0.80 → 0.62 s | 1.029 → 1.591 ms |
| Noise | 35 | 0.44 → 0.35 s | 2.653 → 3.517 ms |

```sh
cargo build --release --locked -p dockcap-lab --bin encode_bench
/usr/bin/time -lp target/release/encode_bench --profile chroma-detail 1920 1080 gradient 120 damage-full-motion
```

An independent comparison with the previous codec checked 16,384 strips
across both profiles, including gradients, saturated pixels, sparse changes,
flat colours and noise. Payloads and pre-reduction lengths matched exactly.
The workspace tests also exercise short final bands, padded rows, acknowledged
replays and the eventual idle frame.

## Row-major comparisons

A missing or rejected damage report requires an exact scan. Reading 16 small
rows for each tile made the encoder jump back and forth across the captured
image. On large textured surfaces the damage encoder now stores cached pixels
in row order. It compares up to eight adjacent tiles' rows together, narrowing
a mismatch to exact 64-pixel spans. This uses byte equality throughout. There
is no probabilistic hash or reduced audit frequency.

Selection happens on the first input of a new geometry. The surface must be
borrowed, at least 512 tiles' worth of visible pixels and a multiple of 64
pixels wide. At least half the sampled top tile rows must vary. Other inputs
keep the compact tile cache. A partial final band, including 1080p's last
eight rows, is zero-padded only in storage. The comparison skips source row
padding. The same memory admission check applies to both layouts.

Local Apple silicon comparison against `7dfefc6`, 2026-12-16. Five pairs per
profile with alternating execution order. Each process did a cold update
and 240 warm updates. Median user CPU seconds include the whole process,
while median warm time covers only CPU preparation. RSS is the median of the
process peaks. Each column shows the tiled result followed by the row-major
result.

| Profile | User CPU seconds | Warm median ms | Peak RSS MiB |
| --- | ---: | ---: | ---: |
| Balanced | 0.77 → 0.41 | 2.925 → 1.407 | 84.0 → 89.6 |
| Chroma Detail | 0.77 → 0.43 | 2.927 → 1.470 | 86.4 → 90.4 |

```sh
cargo build --release --locked -p dockcap-lab --bin encode_bench
for profile in balanced chroma-detail; do
  /usr/bin/time -lp target/release/encode_bench --profile "$profile" 3840 2160 desktop 240 damage-moving
done
```

This synthetic moving stripe omits capture hints intentionally. Timing
improvements did not generalize consistently to full motion or workloads with
reliable sparse hints. The results exclude live macOS capture, USB and panel
presentation. The differential test in `video/damage.rs` compares actual wire
bytes between layouts for both profiles, including replays and missed hints.

## Guarded capture hints and bulk buffer reuse, 2026-12-16

The menu's damage path now forwards frame metadata to the encoder. The
existing change array doubles as a candidate mask. The capture parser accepts
both rectangle dictionaries and typed rectangles. It checks bounds before
normalization, tracks display and content scale, and counts skipped callbacks
in the capture sequence. Dirty rectangles are interpreted in pixel space.

The first frame, forced refresh, training, invalid geometry, scale change,
unknown or empty reports, missing or regressing timestamps, capture gaps
over 50 ms and callback discontinuities use exact full comparisons. More
than 16 rectangles or over half the tiles also trigger a full comparison.
The encoder audits the first eight eligible reports against a full scan and
then every 32nd eligible report. A report that produces zero changes gets
a full check before idle. A detected omission disables hints for the lifetime
of the encoder and forces a complete keyframe. A partial omission between
audits can still leave stale pixels until a later full check or overlapping
update. Existing delivery debt, region expansion and USB acknowledgment
rules apply even on sparse frames.

| 4K workload | Median preparation ms before → after | p95 ms before → after | Process CPU ms before → after |
| --- | ---: | ---: | ---: |
| Balanced, moving stripe | 3.035 → 0.384 | 3.996 → 2.913 | 447.0 → 149.4 |
| Chroma Detail, moving stripe | 2.954 → 0.398 | 3.692 → 3.022 | 436.2 → 154.3 |
| Balanced, full desktop motion | 4.291 → 4.316 | 5.280 → 5.982 | 1012.6 → 989.3 |
| Chroma Detail, full desktop motion | 4.553 → 4.752 | 6.551 → 7.233 | 1021.2 → 1007.7 |
| Balanced, noise motion | 9.623 → 9.332 | 10.854 → 11.089 | 1161.1 → 1137.1 |
| Chroma Detail, noise motion | 10.321 → 10.056 | 11.767 → 11.586 | 1224.2 → 1205.4 |

The table compares the previous throughput preview with the new hinted
path. Medians across six release runs alternate the order of the baseline,
new full scan and new hinted version. The 64-pixel stripe moves across the
desktop for 120 warm samples. Desktop and noise full motion use 32 and 20.
Warm times include construction of synthetic metadata in hinted runs. Process
CPU sums user and system time including fixture work and teardown. Every
one of the 350 encoded updates across the six fixture/profile combinations
matched a separate full-scan encoder byte for byte in a verification pass.
There is no demonstrated general full-motion gain. Desktop motion p95
increased in this run. Actual ScreenCaptureKit reporting, energy, USB time
and panel scanout are outside this benchmark.

The [USB pool](memory-lifecycle.md) was tested separately. A mock endpoint
submitted twelve frames of 40 full chunks plus a different short tail per
frame, with a total of 492 submissions and 32 payload buffer creations.
This counts chunk storage only. Each submission still copies bytes.
Both profiles finished the 1,800-update encoder soak with zero post-warmup
growth in tracked Rust bytes and blocks. The soak excludes USB.

```sh
cargo build --locked --release -j 3 -p dockcap-lab --bin encode_bench
for profile in balanced chroma-detail; do
  for mode in damage damage-hinted; do
    target/release/encode_bench --profile "$profile" 3840 2160 desktop 120 "$mode-moving"
    target/release/encode_bench --profile "$profile" 3840 2160 desktop 32 "$mode-full-motion"
    target/release/encode_bench --profile "$profile" 3840 2160 noise 20 "$mode-full-motion"
  done
done
```

## SIMD coefficient packing and reusable frame state, 2026-12-16

This comparison starts from the compact cache build described below. Both
release builds used the same 3840×2160 synthetic inputs on the same Mac.
The table reports medians across four runs per build, alternating the order
each round. CPU includes fixture generation, source mutation and teardown.
Warm times measure preparation alone. RSS is peak process memory in decimal
MB. These measurements exclude capture, USB delivery and physical scanout.

| Profile | Workload | Frames | CPU ms before → after | Warm median ms | Warm p95 ms | Peak RSS MB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Balanced | Changing uniform color | 32 | 238.0 → 231.0 | 0.615 → 0.444 | 0.907 → 0.691 | 44.8 → 43.9 |
| Balanced | Moving stripe | 80 | 301.6 → 289.3 | 2.921 → 2.827 | 3.202 → 3.010 | 90.2 → 87.1 |
| Balanced | Desktop motion | 32 | 1012.9 → 902.5 | 4.188 → 3.623 | 4.905 → 4.431 | 100.3 → 96.4 |
| Balanced | Noise motion | 20 | 1199.9 → 1056.1 | 9.416 → 8.030 | 10.760 → 9.122 | 138.5 → 138.7 |
| Chroma Detail | Changing uniform color | 32 | 238.8 → 230.7 | 0.598 → 0.446 | 0.871 → 0.559 | 44.9 → 44.0 |
| Chroma Detail | Moving stripe | 80 | 301.8 → 293.4 | 2.891 → 2.856 | 3.098 → 3.058 | 91.0 → 91.2 |
| Chroma Detail | Desktop motion | 32 | 1035.7 → 920.6 | 4.270 → 3.652 | 5.016 → 4.144 | 101.7 → 101.0 |
| Chroma Detail | Noise motion | 20 | 1250.3 → 1109.5 | 9.845 → 8.374 | 10.937 → 9.063 | 143.9 → 144.1 |

Full desktop motion used about 11% less process CPU in both profiles. The
noise workloads used 11–12% less CPU with a small increase in peak RSS.
Small changes in RSS and stripe timings may be run-to-run variation.
Last-frame encoded sizes matched in all 32 paired runs.

- Saturating eight AC coefficients at once allows direct signed indexing
  into 12 KiB of compile-time tables. A 32-bit entry stores the code and
  its bit count. Tests cover every i16 input at both ceilings and compare
  batched output with scalar fields. Current profiles stay within the
  ceilings even at the extrema of the supported pixel range.
- The record builder writes directly into the final frame and backfills
  each header. It reserves the aligned size before appending each strip.
  A buffered reference checks exact bytes across record and band boundaries.
- Up to 62 encoded bytes live inline. A worker can verify a previously
  uniform tile directly in the source rows before encoding its new color.
  Partial tiles still use the padded path. The two delivery ledgers and both
  masks share the [cache budget](memory-lifecycle.md).

| 12-cycle heap probe | Allocation calls before → after | Peak tracked bytes before → after | Checksum on both builds |
| --- | ---: | ---: | ---: |
| Balanced | 269827 → 10993 | 35046494 → 34643814 | 9983540856 |
| Chroma Detail | 269634 → 10768 | 35046494 → 34643814 | 10295742276 |

The same 1,800-update simulation as below favors flat content. Tracked
heap growth after warmup and collection was zero bytes and zero blocks.
The 96% drop in allocation calls corresponds to a 1.15% drop in peak
tracked heap. Neither measure covers macOS capture buffers.

## Compact tile cache and bounded reuse, 2026-12-16

This pass compares release builds on the same Mac before and after the cache
changes, both with the oversized strip fallback. The benchmarks use synthetic
BGRA, no capture or USB. Earlier sections describe previous builds.

| 4K Chroma Detail workload | Samples | Process CPU ms before → after | Peak RSS MB before → after | Warm median ms before → after |
| --- | ---: | ---: | ---: | ---: |
| Changing uniform color | 32 | 849 → 241 | 81.7 → 44.8 | 3.05 → 0.60 |
| Moving 64-pixel desktop stripe | 80 | 299 → 285 | 95.2 → 91.9 | 2.88 → 2.72 |
| Full desktop motion | 32 | 1180 → 1028 | 100.4 → 101.8 | 4.84 → 4.14 |
| Full noise motion | 20 | 1242 → 1246 | 144.3 → 144.2 | 9.48 → 9.57 |

Each entry is the median of three runs with order reversed in run two.
Process CPU sums user and system time including fixture work and teardown.
RSS is the maximum per process in decimal MB. Warm times measure preparation
alone. Noise p95 grew from 10.04 to 11.66 ms in this short run. No improvement
is established for noise. Reusing even large strip buffers raised peak noise
RSS to 164.9 MB in an earlier experiment, so recycling is limited to payloads
up to 2048 bytes. Changed strips can round allocation up to a 64-byte multiple.
Existing buffers with over 192 spare bytes are replaced. Every reused output is
cleared, including reserved bits and padding.

The compact path compares every channel across the zero-padded tile. A flat
tile has zero AC and only three initial DC deltas. It can bypass the transform
and store one pixel. Tests compare 2,560 constant inputs across the two
profiles with the general transform and exercise alpha, padding, raw/flat
transitions, cache accounting and budget failure. See [ownership limits](memory-lifecycle.md).

| 12-cycle heap probe | Allocation calls before → after | Peak tracked bytes before → after | Checksum on both builds |
| --- | ---: | ---: | ---: |
| Balanced | 983756 → 269822 | 68123388 → 35046502 | 9983540856 |
| Chroma Detail | 983787 → 269640 | 68136078 → 35046494 | 10295742276 |

Each probe uses 1,800 mock updates after warmup and favors flat content.
The warm post-collection delta was zero bytes and blocks for both profiles.
This excludes native retention and does not predict the driver's total footprint.
Run each build separately with the same inputs.

```sh
cargo build --locked --release -j 3 -p dockcap-lab --bin encode_bench --bin encoder_soak
for profile in balanced chroma-detail; do
  /usr/bin/time -l target/release/encoder_soak --cycles 12 --profile "$profile"
done
for input in "black 32 damage-full-motion" "desktop 80 damage-moving" "desktop 32 damage-full-motion" "noise 20 damage-full-motion"; do
  echo "$input" | xargs /usr/bin/time -l target/release/encode_bench --profile chroma-detail 3840 2160
done
```


The first 2026-10-16 offline pass reduced completed-process CPU time by about 23% for
synthetic desktop full motion, 25% for noise full motion, and 17% for a moving
stripe. These measurements do not replace the earlier live driver-versus-vendor
comparison. The running TV driver was left in place; the optimized code has not
been physically validated in a restarted display session.

The second pass below brings cumulative offline CPU savings to **45% for desktop
full motion and 49% for noise stress**, relative to the original executable.
The requested 70% target has not been reached. These are encoder-process costs,
not a new live driver CPU measurement.

## Profile and changes

An eight-second, one-millisecond macOS `sample` recording of the owned offline
4K full-motion encoder found colour/Haar analysis and strip encoding dominant
among active leaf samples, followed by memory copying. The main thread's join
wait is wall time, not CPU work. The recording contains short-lived worker
threads and is not a precise instruction-level CPU attribution.

The Rust implementation now:

- Emits Haar detail coefficients directly in wire order and retains only smaller
  LL planes, removing full-block snapshots and a separate permutation pass.
- Uses two compile-time signed coefficient codebooks (24,560 read-only bytes)
  for the existing 9/10-bit token ceilings. Quantization, clipping and wire grammar
  remain unchanged. No new runtime allocation is needed for these tables.
- Compares cached tiles against borrowed source rows in place. It avoids copying
  and zeroing a 4 KiB scratch tile just to decide whether that tile changed.
  Geometry reset owns the invariant that cached edge padding is zero; source
  row padding is excluded, and visible alpha still participates in cache identity.
- Reuses at most eight owned Rayon 1.12.0 workers, with 2 MiB requested stacks
  each plus OS/runtime overhead. Borrowed work finishes before `install` returns
  or unwinds. The owner drops the pool and joins every admitted thread, including
  partial construction failures. No global Rayon pool or retained capture queue
  is used. See the [Rayon lifecycle contract](https://docs.rs/rayon/latest/rayon/struct.ThreadPoolBuilder.html#method.spawn_handler).
- Recycles one encoded-output allocation only after the matching completion token
  is acknowledged. The next preparation moves that allocation into its builder;
  an in-flight token cannot be modified. Capacity exceeding the next caller's
  output budget is discarded; geometry changes clear it. This is separate from
  the codec cache budget and remains bounded by the prior output limit.

In this first pass the codec remained safe Rust under `forbid(unsafe_code)` with
no new library or OS dependency. Rayon belongs to the host frame-work owner in `dockcap`.
Both existing profiles remain lossy; these optimizations do not establish a new
codec or hardware capability. A separate quantization-pass experiment was slower
and was not retained.

## Measurements

All rows use 3840x2160 and `chroma-detail`, the same deterministic inputs and
three alternating paired completed processes. Each process also encodes one
initial frame. The table gives medians across runs; frame p95 is the median of
within-run p95 values. CPU is user+system time, not instantaneous CPU percent.

| Workload | Process CPU, before → after | Warm preparation median | Warm preparation p95 | Process wall time | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Synthetic desktop, full motion (120 warm frames) | 7.92 → 6.10 s | 10.482 → 6.735 ms | 11.447 → 7.553 ms | 1.72 → 1.25 s | 410.84 → 99.97 MiB |
| Noise stress, full motion (60 warm frames) | 6.94 → 5.18 s | 19.388 → 13.090 ms | 24.777 → 15.106 ms | 1.54 → 1.07 s | 1698.91 → 140.66 MiB |
| Moving 64-pixel stripe (600 warm frames) | 2.57 → 2.14 s | 3.972 → 3.254 ms | 4.435 → 3.696 ms | 2.52 → 2.11 s | 91.83 → 91.47 MiB |
| Static cached-frame serialization (120 warm frames) | 0.49 → 0.46 s | 3.384 → 3.339 ms | 4.731 → 3.779 ms | 0.51 → 0.47 s | 90.06 → 90.02 MiB |

Full-motion median preparation improved by about 36% for desktop and 32% for
noise. Static cached-frame results are broadly unchanged; that case repeatedly
serializes a complete cached frame and is not a live idle-screen CPU measurement.
An initial 120-frame stripe run had a worse p95 despite a better median. The
600-frame follow-up above improved median, p95 and p99; retain both observations
rather than treating this as a guarantee of uniform physical frame pacing.

Per-frame timers cover CPU preparation only, excluding source mutation,
deallocation, capture and USB. Process CPU/wall/RSS include fixture creation,
source mutation and teardown, and all worker threads; the encoder creates no
child processes. Build, agent/orchestration cost and agent token usage were
unmeasured. First-frame timings are process-cold, not machine-cold, and are
retained in the raw reports. The machine was not isolated; power/thermal state
and background apps were not independently controlled. The working display
session remained active. These are small local samples, not universal speedups.

A separate noise heap probe observed approximately 96 MB live Rust storage and
125 MB peak while RSS rose far higher. Pool reuse alone did not fix the high RSS;
output reuse reduced it in the final measurements. Live Rust allocation, native
allocation and allocator-retained resident pages remain different quantities;
this is not an attribution of every resident page or an absence-of-leaks proof.

## Correctness and lifecycle evidence

All 230 workspace tests pass, with two interactive capture tests ignored;
workspace/all-target Clippy with warnings denied and formatting pass. Tests
retain the independent scaled transform reference, analytical coefficient
fixtures, decoder configuration golden and bounded bit-writer reference. The new
coefficient test checks 130,566 input/ceiling combinations against the former
scalar wire construction, including saturation and integer extremes. The 63
stable laboratory scope/size/fidelity/collision records match the pre-change
baseline after timing fields are removed. Last-update sizes match in each
paired workload; their complete contents are covered separately by codec and
framing tests rather than inferred from size alone.

New lifecycle regressions cover worker reuse and join at drop, partial pool
construction failure, completion of other borrowed work after an error or panic,
subsequent pool admission, output immutability before acknowledgement, buffer
reuse afterward, smaller-budget failure/recovery and changed edge pixels versus
row padding. Existing cache, acknowledgement debt, abandonment, geometry and
outgoing-budget failure regressions also pass.

Each profile completed 12 measured encoder lifecycle cycles after one warm-up:
1,800 acknowledged mock updates, including overlapping refreshes and failure/
geometry scenarios. Each cycle returned to the warmed Rust allocation baseline:
zero additional bytes or blocks. Warm-up itself retained 72,952 bytes in 38
blocks; their precise ownership is not fully attributed and they are not called
leaks or free of leaks. Native allocations, real USB, ScreenCaptureKit, hours-long
sessions and sleep/wake are outside this soak. Source-frame/output buffers and
worker pools must all drop before its per-cycle comparison.

## Second pass: integer SIMD and token batching

The production front end now processes eight independent 8x8 blocks per vector.
It uses the same wire-order transform as scalar diagnostics, compiled for
`wide::i16x8`. Colour/Haar coefficients have magnitude at most `64 * 255 = 16320`;
profile construction also checks that quantizer rounding intermediates fit signed
16-bit lanes. Quantization, luma clipping and decoder words are unchanged.
SIMD comparisons find the last nonzero coefficient per block, and 8x8 transposes
store contiguous 16-bit coefficient rows instead of scalar 32-bit scatter writes.
Public unquantized diagnostic coefficients retain their 32-bit representation.

AC output combines three existing tokens before updating the bit accumulator.
Their total length cannot exceed 60 bits. The bounded writer still flushes at
most one 64-bit word per call and reports required capacity on overflow. The two
AC ceilings are compile-time parameters; the private serialization owner calls
the exact 10/10/9-bit plane paths directly. No new stream or decoder mode exists.

`wide` 0.7.33 is a pure Rust dependency, selected to preserve the workspace's
Rust 1.82 minimum. Its integer SIMD has target-specific implementations and a
portable fallback. This crate still forbids unsafe code; dependencies use their
own policies, including intrinsics internally. Measurements here cover Apple
Silicon only. Hosted cross-platform checks have not been run in this session.

Three runs per variant/workload use cyclic order (original/first-pass/SIMD,
first-pass/SIMD/original, SIMD/original/first-pass). Same inputs, modes, profile,
sample counts and process-cost definitions as above. All last-update sizes match.

| Workload | Original CPU → first pass → SIMD | Cumulative CPU reduction | Warm preparation median, original → SIMD | Warm preparation p95, original → SIMD | Wall time, original → SIMD | Peak RSS, original → SIMD |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Desktop full motion, 120 warm frames | 7.70 → 5.90 → 4.24 s | 44.9% | 10.112 → 4.644 ms | 10.994 → 5.136 ms | 1.66 → 0.99 s | 410.86 → 96.41 MiB |
| Noise full motion, 60 warm frames | 6.67 → 4.96 → 3.40 s | 49.0% | 18.104 → 9.087 ms | 22.575 → 9.702 ms | 1.44 → 0.82 s | 1811.23 → 139.89 MiB |
| Moving stripe, 600 warm frames | 2.50 → 2.00 → 1.86 s | 25.6% | 3.851 → 2.839 ms | 4.320 → 3.085 ms | 2.45 → 1.84 s | 91.64 → 91.41 MiB |
| Static cached serialization, 120 warm frames | 0.44 → 0.43 → 0.41 s | 6.8% | 3.145 → 3.084 ms | 3.496 → 3.186 ms | 0.45 → 0.42 s | 90.05 → 90.00 MiB |

Static cached serialization is largely unaffected and its warm p99 rose from
3.697 to 4.316 ms. This is not a universal pacing improvement. First-frame
timings, all repeats and executable digests are retained in
`encoder-simd-final-pairs.json`. Compared with the first pass in these same runs,
SIMD reduces full-motion process CPU by approximately 28% desktop / 31% noise.
Preparation time improves more than process CPU because fixture mutation and
other serial work remain. Agent tokens, orchestration/build costs, energy and
end-to-end latency remain unmeasured.

An offline noise sample after the SIMD front-end change identified strip
serialization as the largest active leaf, followed by copying and the batched
front end. It motivated token batching. Wait samples are not CPU attribution.
Zero-only shortcuts and contiguous packed-pixel input experiments gave mixed
results and were removed. Factoring the Haar butterfly into shared sums and
differences produced no meaningful gain and was also removed. See
[research candidates and compatibility limits](encoder-research.md) for the
arXiv review and the proposed bounded prefix-offset experiment.

Validation: 233 workspace tests pass, two interactive capture tests are ignored;
all-target workspace Clippy with warnings denied and formatting pass. New checks
exhaust every reachable raw coefficient for both profiles' SIMD quantizers,
compare 192 complete extreme/random strips per profile against scalar values,
last positions and bytes/errors, and compare all AC lengths against independent
scalar token grammar. The bitwise writer reference now covers 1..60-bit fields.
The 63 stable lab fidelity/size/scope/collision records match the original
baseline after timing fields and sample counts are excluded.

Both profiles repeat 12 measured lifecycle cycles after one warmup, 1,800 mock
updates each: zero additional retained warm Rust bytes/blocks. The same
72,952-byte/38-block cold warmup retention remains unattributed. Peak tracked Rust
heap is 68,151,948 bytes balanced / 68,164,638 bytes chroma-detail. This is not a
native-framework, USB, RSS or hours-long leak guarantee. No new runtime queue,
worker count, cache policy or live display configuration was introduced.

## Prefix-offset implementation and decision

Two Rust implementations were tested on 2026-10-16. An eight-token exclusive
scan placed contributions into four owned 64-bit scratch words. Its first paired
comparison used approximately 23% more desktop CPU and 35% more noise CPU than
the existing packer. A four-token refinement packs at prefix offsets into a
`u128`, then emits up to two complete words and retains the remaining bits.
Four tokens occupy at most 80 bits; including at most 63 pending bits bounds the
combined state at 143 bits. The branch that reads above bit 128 requires at
least 48 prior pending bits, so no shift by 128 is possible. The implementation
allocates no heap storage and shares the existing coefficient codebooks and
bounded stream writer. Neither variant changes quantization or the wire grammar.

The four-token version is retained behind `experimental-prefix-packing`, disabled
by default. The eight-token prototype is an external analysis artifact only.
This is a scalar/instruction-parallel prefix-offset experiment, not a full SIMD
scan or GPU implementation. The final three-variant comparison checks the
pre-experiment executable, the retained default and the opt-in implementation.
The default remains three-token packing because no completed-task win was found.

The final comparison uses three cyclic ordered completed runs per variant and
workload, 3840x2160/chroma-detail. Table entries are run medians; the full artifact
also includes the pre-experiment control, commands, SHA-256 values, first-frame
and p99 timings. As above, CPU is process user+system time and RSS is per-process
peak; the encoder creates no child processes.

| Workload | Default → prefix CPU | Warm median | Warm p95 | Process wall | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Desktop full motion,120 warm | 5.43 → 5.64s | 22.163 → 23.259ms | 53.128 → 55.950ms | 4.16 → 4.18s | 94.09 → 95.97MiB |
| Noise full motion,60 warm | 4.29 → 4.85s | 12.779 → 13.334ms | 15.157 → 19.318ms | 1.05 → 1.14s | 138.58 → 137.91MiB |
| Moving stripe,600 warm | 1.89 → 1.98s | 2.905 → 3.026ms | 3.232 → 3.314ms | 1.87 → 1.95s | 91.56 → 91.44MiB |
| Cached static,120 warm | 0.43 → 0.41s | 3.158 → 3.109ms | 3.412 → 3.368ms | 0.44 → 0.43s | 90.08 → 90.02MiB |

Prefix CPU increased approximately 4% for desktop motion, 13% for noise and 5% for
the moving stripe in this final set. Static serialization does not exercise AC
packing after the first cached frame, so its small apparent improvement is not
a steady-state packing win. Desktop timing was highly variable across all three
variants; its wall time and p95 were much higher than earlier runs for reasons
not established by this experiment. The pre-experiment control and retained
default have similar process CPU costs; do not infer a new default improvement
or uniform pacing from this noisy set. The prior 45%/49% cumulative savings were
measured in an earlier run with different background/session state; do not
recalculate them using these new absolute times. The 70% target remains unmet.

Both configurations pass 236 workspace tests, with two interactive capture tests
ignored. All-features/all-target workspace Clippy with warnings denied and
formatting pass. Prefix checks compare exact bytes at all 64 pending alignments,
all AC lengths 0..63 and four input families (zero, saturation, full-range random
and random mixed magnitude), plus capacity overflow accounting. Both profiles'
63 stable laboratory fidelity/size/scope/collision records match the original
baseline independently for each build. No physical hardware trial was made.

### Heap probe correction and limits

The old exact-baseline probe rejected both negative and positive live-heap
deltas. In this experiment it rejected a 9,216-byte/4-block decrease and later
observed a 6,912-byte/3-block increase. These results were retained, not retried
away. A temporary, non-performance allocation trace identified a 2,304-byte
allocation in `crossbeam_epoch::Collector::register`, reached through
`crossbeam_deque::Stealer::steal` from a Rayon worker. The trace and pinned
Crossbeam 0.9.21 source explain deferred participant reclamation after joined
workers. This attributes the traced allocation, not every cold or resident byte.

The diagnostic now performs eight bounded best-effort epoch collection attempts
after warmup and each fully completed lifecycle, and reports the largest
**pre-collection** heap delta separately. Crossbeam's
[`Guard::flush`](https://docs.rs/crossbeam-epoch/0.9.21/crossbeam_epoch/struct.Guard.html#method.flush)
is not an all-garbage-freed barrier. Any positive post-collection byte or block
growth against the immediately preceding completed cycle still fails; a
decrease advances that checkpoint and is reported as cleanup. A regression checks
that growth after a decrease fails even below the original warmup watermark.

The JSON fields `warm_delta_rust_bytes` and `warm_delta_rust_blocks` replace the
misleading `remaining_rust_*` names: they are signed changes from the warm
baseline. `cleanup_cycles`, `diagnostic_reclaim_passes_per_cycle`,
`max_pre_reclaim_delta_bytes`, `max_pre_reclaim_delta_blocks` and `heap_policy`
make the acceptance boundary explicit. `crossbeam-epoch` is a direct laboratory
dependency already present transitively through Rayon; no codec dependency or
driver collection loop was added. Diagnostic collection is absent from the
timed encoder benchmark and normal driver.

Both profiles and both packers completed 12 measured cycles after warmup,
1,800 mock updates per run, with zero net warm Rust bytes/blocks after diagnostic
collection. Each run observed up to 65,872 bytes/30 blocks above that baseline
before collection, and retained 11,456 cold/warmup bytes in 10 blocks afterward;
that remaining cold storage is not fully attributed. These results do not establish zero retention before collection,
zero cold storage, native/RSS leak freedom or hours-long stability. Heap-probe
elapsed times include diagnostic work and must not be compared to older soak
timings as encoder speedups.

External artifacts: `encoder-prefix-final-pairs.json`, the earlier
`encoder-prefix-eight-pairs.json` / `encoder-prefix-four-pairs.json`,
`encoder-prefix-{triple,prefix4}-soak-{balanced,chroma-detail}.json`,
`encoder-prefix-{triple,prefix4}-fidelity.jsonl`,
`encoder-prefix-{default,experimental}-tests.log`, `encoder-prefix-clippy.log`,
`encoder-prefix-format.log`, `encoder-prefix-allocation-trace.stderr` and the
uncollected failure reports. Final measurements followed an interruption after
which the prior live driver was absent; the menu app was paused and only two
displays were online. These are offline comparisons, with no physical frame
pacing, capture, USB, energy or native leak claim. Agent/orchestration/build
costs and token usage remain unmeasured.

## Reproduction and retained evidence

For the optional prefix-offset experiment, build into separate directories so
one feature selection cannot replace the other executable:

```sh
cargo build --release --locked -p dockcap-lab --bin encode_bench --target-dir target/packing-triple
cargo build --release --locked -p dockcap-lab --bin encode_bench --features experimental-prefix-packing --target-dir target/packing-prefix
/usr/bin/time -l -p target/packing-triple/release/encode_bench --profile chroma-detail 3840 2160 desktop 120 damage-full-motion
/usr/bin/time -l -p target/packing-prefix/release/encode_bench --profile chroma-detail 3840 2160 desktop 120 damage-full-motion
cargo test --locked --workspace --features dockcap-lab/experimental-prefix-packing
```

`packing` in benchmark JSON comes from `haar::PACKING_NAME`, the codec's build
selection. Cargo feature unification means an all-features workspace build also
selects the experiment; normal driver builds must leave that feature disabled.
The feature does not select a new wire format or hardware capability.

```sh
cargo build --release --locked -p dockcap-lab --bin encode_bench --bin encoder_soak --bin codec_compare
cargo run --release --locked -p dockcap-lab --bin encode_bench -- --profile chroma-detail 3840 2160 desktop 120 damage-full-motion
cargo run --release --locked -p dockcap-lab --bin encode_bench -- --profile chroma-detail 3840 2160 noise 60 damage-full-motion
cargo run --release --locked -p dockcap-lab --bin encode_bench -- --profile chroma-detail 3840 2160 desktop 600 damage-moving
cargo run --release --locked -p dockcap-lab --bin encoder_soak -- --profile chroma-detail --cycles 12
```

Run `/usr/bin/time -l -p` on the built encoder executable to reproduce completed
process costs without including Cargo. To sample, launch a longer finite encoder
run, select its freshly observed PID, and use `sample PID 5 1 -mayDie -file NEW.txt`.
Never substitute the live display driver PID for this offline experiment.

External analysis evidence, excluded from source releases:

- `encoder-profile-before.sample.txt`, `encoder-profile-before-identity.json`:
  original profile and exact executable identity.
- `encoder-optimized-final-v2-pairs.json`: final paired reports, raw process costs,
  commands and before/after executable SHA-256 values.
- `encoder-optimized-region-tail-pairs.json`: longer partial-update follow-up.
- `encoder-final-fidelity.json`, `encoder-final-workspace-tests.log`,
  `encoder-final-clippy.log`, `encoder-final-format.log`: verification.
- `encoder-final-soak-balanced.json`, `encoder-final-soak-chroma-detail.json`:
  exact heap/operation counters and cold/warm scope.
- `encoder-noise-heap-probe.*`: separate Rust-heap observation; diagnostic
  allocations and instrumentation are excluded from timing claims.
- `encoder-simd-final-pairs.json`: second-pass original/first-pass/SIMD reports,
  exact commands, process costs and executable digests.
- `encoder-simd-8block-pairs.json`, `encoder-simd-transpose-pairs.json`,
  `encoder-simd-entropy-pairs.json`, `encoder-simd-entropy-triples.json`,
  `encoder-simd-const-limit-pairs.json`: incremental comparisons.
- `encoder-simd-noise.sample.txt`: owned offline noise profile.
- `encoder-simd-soak-{balanced,chroma-detail}.json`,
  `encoder-simd-fidelity.jsonl`, `encoder-simd-workspace-tests.log`,
  `encoder-simd-clippy.log`, `encoder-simd-format.log`: second-pass validation.

The historical 292% RustDisplay versus 27% DisplayLink CPU figures remain the
last matched live comparison. They used a different workload/topology/scaling
than these offline tests. Do not apply the offline percentages to 292% and report
that as a new measured live result. The next integration check is a controlled
live before/after run at identical mode, scaling, workload and display topology,
with physical output, frame pacing and recovery checked separately.


## Large-frame asynchronous delivery (2026-10-16)

A 30.18-second user-started video observation at native4K60, HiDPI2304×1296,
chroma-detail and damage delivery reported47.96 acknowledged captured updates/s
(mean of30 reporting windows; range32–58). Source video cadence and browser
dropped frames were not independently verified. Of1450 logged video updates,
469 used async delivery; these include maintenance replays, unlike delivered FPS.
One synchronous window averaged9.54ms encoding plus16.29ms blocked USB per
update. This supports investigating the2MiB async admission threshold, rather
than establishing a codec-only or hardware bandwidth limit. The video has since
stopped changing; a subsequent idle stack sample is not a video-load profile.

The transport now refills a32-transfer sliding window from the original immutable
prepared update. It retains at most2MiB of outgoing transfer-buffer bytes per
connector, alongside the already budgeted encoded frame, without a second
frame-sized staging copy. Synchronous delivery uses the same completion ledger
with its existing eight-transfer window. Both paths use a single two-second
frame deadline; asynchronous polling never waits for an unavailable completion,
and late failures poison the ledger and retain unreaped cleanup ownership.
Refills copy chunks into endpoint-owned buffers; this is not a zero-allocation
buffer-pool implementation. Codec bytes and image quality are unchanged.

Focused dockcap/CLI/menu tests and strict Clippy passed. Tests cover large-frame
multi-window byte continuity, nonblocking refill, unchanged deadlines, late
refill failure, payload-length mismatch, cancellation and cleanup retry. The updated driver then started through the signed menu app’s driver override,
restored the saved layout, and the user confirmed clean physical output. A first
30.10-second follow-up recorded944/944 logged transport updates using async
delivery, with no logged errors. However wire traffic averaged1.87MiB/s versus
107.58MiB/s in the earlier video sample, so its27.4 average acknowledged FPS is
not sufficient evidence of a comparable workload or a performance improvement.
Active fullscreen playback and source cadence still need confirmation. The installed permission-bearing menu
bundle is preserved for the first driver-override trial to avoid invalidating
its ad-hoc signature during the comparison.


After the user restarted playback, a second30.10-second observation recorded
56.39 acknowledged updates/s (29 reporting windows,40.3–58.5), versus47.96 in
the earlier driver observation. All1710 logged transport updates were async,
with149.55MiB/s mean wire traffic and3.51ms mean blocked USB time per update.
Encoding averaged6.45ms; the worst observed acknowledgement gap was142.35ms.
There were no logged errors. This is improved observed throughput, not sustained
60fps or a controlled identical-segment speedup; browser/source cadence and
physical scanout timestamps remain unmeasured. The original CPU report used incorrect time units; the corrected estimate
from rounded counters is192.9% of one core across menu and driver, excluding browser, WindowServer and GPU work.
Combined resident memory rose from179.95MiB to194.09MiB; sampled individual
peaks were42.78MiB and186.95MiB (not necessarily simultaneous). This short run
does not establish a leak or long-session memory stability. Evidence:
`rustdisplay-async-video-20261016-220411.{json,log}`. Driver SHA-256:
`5725fb0443d5690ab63496bc7c3c0192f0f6c23003eb3c07715edd9f7a205431`.
The running trial uses the installed menu's `--driver` override; the bundled
default executable has not been replaced or re-signed.


## Capture boundary timing (2026-10-16)

The capture owner now reports consumed timing windows, independently of USB
acknowledgement pacing: source presentation timestamp gaps, sink-entry wall-clock
arrival gaps, the receiver sink-lock wait, and time inside the sink (including
its pipeline lock, encoding and USB). Counters use constant-size totals and
maxima; reporting does not retain a per-frame sample history. Missing source
timestamps break source-clock continuity, regressions remain explicit, and
window drains retain clock anchors so a reporting boundary cannot hide a gap.
These metrics do not measure physical scanout or establish source-video cadence.
Tests cover window continuity, missing/regressing timestamps and recovery;
182 focused tests, strict Clippy and formatting passed, with two interactive
capture tests ignored. A three-second active-video stack sample overlapped the
start of `rustdisplay-async-video-20261016-220653` (54.04 mean delivered FPS), so
that sample is not an uncontaminated throughput baseline. The timing-instrumented
revision launched through the existing signed app's driver override, preserving
native4K60, logical2304×1296 and the saved three-screen positions. Its live
video-load timing comparison remains pending.


The timing-instrumented capped run (`rustdisplay-async-video-20261016-221311`)
measured56.54 mean acknowledged updates/s (54.0–57.9), with source gaps averaging
17.69ms and sink work10.72ms per callback (33.94ms maximum). No source timestamps
were missing or regressing; receiver-lock waits were negligible. The arrival
and presentation timestamp gaps follow different clocks and are never directly
subtracted. Source gaps do not alone prove whether capture throttling, browser
cadence or backpressure produced a missed interval.

Apple documents `minimumFrameInterval` as an update throttle, with zero selecting
the maximum supported frame rate. The owned dock virtual source already runs at
the requested monitor cadence. The next revision therefore uses explicit
`FrameRate::DisplayRefresh` only when the requested capture cap equals the selected
rounded refresh, retaining `FrameRate::Capped(n)` otherwise. General capture keeps
its capped default. The library replaces `CaptureConfig::fps` with `frame_rate`
and rejects invalid cap values before stream side effects. Output timing, codec,
queue depth and layout are unchanged. Sources: [Apple frame interval docs](https://developer.apple.com/documentation/ScreenCaptureKit/SCStreamConfiguration/minimumFrameInterval)
and the installed objc2-screen-capture-kit0.3.2 binding. Context7 lookup found no
matching ScreenCaptureKit API documentation; the official documentation was used
as fallback.242 workspace tests and strict workspace/all-target Clippy passed,
with two interactive capture tests ignored; formatting passed.

The first native-refresh30.14-second video sample
(`rustdisplay-async-video-20261016-221652`) averaged57.97 acknowledged updates/s
(range33.2–62.5 in reporting windows, including early stalls and later catch-up).
All1758 logged transport updates used async delivery. The last16 windows were
59.0–60.4, prompting a longer unchanged-state sample. These are USB-observed
logical updates, not independently verified physical scanout. Mean encoding was
7.36ms, mean blocked USB5.09ms, sink work12.50ms (98.52ms maximum). Source gaps
averaged17.44ms, with133.33ms maximum. No logged errors. Combined resident memory
fell from201.28MiB to181.29MiB; the corrected CPU estimate from rounded counters is220% of one core, excluding
browser/WindowServer/GPU. Video segment equivalence and browser dropped frames
remain unverified. Current driver SHA-256:
`22bec130b17572ba305b100d09ecb081e6f79912234368a4aa00fc72e429bb80`.


### CPU counter correction

The first live-video measurement script incorrectly treated `proc_pid_rusage`
CPU-time counters as nanoseconds. This Apple Silicon Mac reports them in Mach
absolute-time ticks with a verified `mach_timebase_info` ratio125/3. Earlier
script-reported CPU percentages must be multiplied by41.6667; this correction
does not affect frame delivery, byte traffic or memory measurements. The
corrected script records raw counter deltas and the timebase before calculating
CPU. A controlled0.3-second CPU loop measured0.266452seconds with Python
`process_time` and0.266508seconds with converted rusage counters (ratio1.00021).
A fresh `ps` snapshot independently showed206.4% for the active driver, consistent
with the corrected scale. Raw old reports are retained; estimates from their
rounded CPU percentages are indexed in
`video-cpu-counter-correction-20261016.json`. They do not establish new matched
CPU comparisons against DisplayLink.

The unchanged native-refresh60.23-second follow-up
(`rustdisplay-async-video-20261016-221808`) averaged59.39 acknowledged updates/s
(range52.1–60.8 across59 windows), with source gaps averaging16.84ms and all3540
transport updates using async delivery. Sink work averaged10.34ms, with58.05ms
maximum; worst acknowledgement gap was96.69ms. This approaches60fps but does not
establish perfectly stable60fps or physical scanout cadence. No errors were
logged. Combined resident memory rose from187.86MiB to229.91MiB; longer-session
retention remains unresolved. Corrected process CPU is approximately192.1% of
one core, estimated from rounded old counters. A fresh corrected-counter30.08-second sample
(`rustdisplay-async-video-20261016-221847`) independently measured193.28% combined
process CPU (driver193.09%, menu0.19%). It ended with a low-change2fps reporting
window and averaged54.89fps overall, so it must not replace the preceding
unchanged60-second throughput observation or imply a matched-workload CPU gain.
No errors were logged. Combined resident memory ended at199.69MiB, lower than
the preceding sample's229.91MiB end. These fluctuations do not establish a leak
or long-session safety. The current run retains the signed menu's explicit
driver override; the bundled default driver remains unchanged.


## Publication documentation and completion cleanup

The README now reflects confirmed managed startup, current capture cadence and
the corrected performance scope. Hardware, physical scanout, reconnect and
long-session limitations remain explicit. Original attribution and protocol
provenance are retained in the technical documentation.

Synchronous and asynchronous session completion now use one acknowledgement
owner for cache debt, frame sequence, replay timing, output budget and captured
update counters. Transfer-specific timing remains at its respective caller.
The completion ledger and codec remain shared; no wire format, quantization or
resource limit changed.183 affected dockcap/CLI tests and strict all-target
Clippy passed, with two interactive capture tests ignored; formatting and local
documentation links passed. This final refactor has not been installed or
hardware-tested; the existing working native-refresh driver remains running.


### Naming and ownership pass

The capture adapter is now `CaptureSink` with a `SinkHandle`; source-display IDs,
submitted-frame counters and encoded-byte limits have explicit names. The video
transfer ledger names its byte offsets, pending chunk lengths and synchronous/
asynchronous window bounds by their units. CLI reporting timestamps and counters
are explicit, and help strings are maintained as readable multiline Rust text.
The future virtual-display label uses RustDisplay while saved data paths and
protocol identities remain compatible. Superseded adapter names have no runtime
aliases. RAII fields that intentionally retain native resources remain owned.
The shared acknowledgement path remains the only owner of committed presentation
state.242 workspace tests passed (two interactive capture tests ignored), strict
workspace/all-target Clippy and formatting passed, local documentation links
resolved, and the evidence index parsed. No new performance gain or physical
verification is claimed for this source cleanup. The working driver was not
replaced or restarted; publication remains a separate step.
