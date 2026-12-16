# Image fidelity and lossless transport investigation

Status: an opt-in `chroma-detail` Ridge trial is running at native 3840x2160 /
60 Hz, retaining 2304x1296 logical HiDPI sizing and the exact saved arrangement.
USB-completed frames are observed. The user confirms native 4K60 is clearly
sharper and motion is acceptable; this is the preferred tested setup. The preceding 1440p120 trial was visible and smooth but showed no clear
perceived quality improvement. The candidate is not selected as a quality winner.
Both available Ridge profiles are lossy. No exact-RGB hardware path has been
established. `balanced` remains the default and retains its pinned configuration.

## Pixel preservation criterion

A codec is RGB-lossless only when every decoded RGB value equals its captured
input for every supported input. Alpha is not transmitted to the opaque display.
The production encoder maps both opaque black and black with one blue channel
increased0→1 at(x2,y0) to identical bytes. This collision disproves losslessness
without depending on firmware rounding or the diagnostic inverse model.

`cargo run --release -p dockcap-lab --bin codec_compare` parses the actual emitted
strip bytes, reconstructs coefficients, and reports pixel/channel mismatches for
flat colours, fine coloured edges, synthetic photo-like texture and noise. It is
an offline mathematical diagnostic, not a firmware emulator. Nearest/floor
inverse rounding policies are explicitly labeled; native rounding, colour
management and physical output remain unknown. Exact unquantized inverse tests
confirm that the colour/Haar front end itself is reversible.

The published quantization data now has one owner shared by encoder, diagnostic
dequantization and decoder arm configuration. The complete1104-byte existing
configuration is pinned by a SHA256 golden; this refactor changes no validated
wire bytes. The previously running driver has stopped.

## Current diagnostic measurements

Nearest-rounding model,1024 RGB pixels per strip:

| Input | Pixels changed | Mean absolute channel error | Maximum error |
| --- | ---: | ---: | ---: |
| Flat primaries/grays |0|0|0|
| Fine coloured edges |1024|3.0417|9|
| Synthetic photo-like texture |1016|2.4284|11|
| Deterministic noise |1024|3.0524|13|

These are8-bit code-value errors, not measured television errors or perceptual
scores. The one-code-value collision is the rounding-independent proof.

## Why a quantization-off switch is insufficient

Without quantization, reachable luma DC is16320; adjacent red/green blocks can
produce chroma DC predictor delta32640. Existing entropy ceilings are10 bits
for DC/chroma AC and9 bits for luma AC. The current writer saturates magnitudes.
Unit-step quantization would still clip, and larger tokens change stream size
bounds and must agree with the hardware's decoder/codebooks. A new Rust-only
compressor cannot be used on the wire without a decoder the dock understands.
The record limit is4062 encoded strip bytes; raw RGB24 for64x16 is
3072bytes, but no supported Ridge raw-strip opcode/fallback is established.

## Scaling and bandwidth are independent constraints

In the 1440p120 configuration, logical2304x1296 is rendered at4608x2592, downsampled by ScreenCaptureKit
to2560x1440, then scaled to the4K panel. Lossless transport would preserve the
captured1440p pixels, not reconstruct the detail discarded by scaling.4K60 is
an established alternative;4K120 exceeds the reconstructed Ridge clock limits.

Full-frame RGB24 at1440p120 is1,327.10MB/s before protocol overhead. The observed
5Gbit/s USB link cannot carry arbitrary uncompressed full-motion frames at this
rate. Lossless compression ratios depend on image content; arbitrary noise
cannot guarantee enough compression. Changed-region reuse helps static work,
but universal lossless120FPS is not a justified promise.

## Evidence and remaining work

The supplied vendor ARM64 artifact SHA256 is
`67da2844993685d87eef41f959a9398df50df44331d2b76bc8666304ea08eaeb`.
REA/Ghidra observations and source provenance are retained in
`../displaylink-protocol-analysis/quality-native-*` and
`rust-codec-fidelity.jsonl`. Existing fixed Vino reference is commit
`3dfa2df6107cd046d9732d352e1b15fbd77f14ab`. No GPL implementation bodies are
linked or copied into this driver.

Vendor raw/RLE routines and byte-copy commandAF60 exist. Compatibility with the
active Ridge decoder, pixel layout, negotiation and transport encapsulation
remain unresolved. Firmware SPKG payloads are opaque; high entropy alone does
not establish compression, encryption, CPU or executable layout. No firmware
was patched/flashed or vendor application executed during this investigation.

## Offline byte-preserving command reconstruction

`displaylink::codec::raw_bytes` reconstructs the native AF60 command at
`0x100297f2c`: `AF 60 address24BE count8 rawBytes`, with count zero meaning
256 bytes. The address is a byte address, not a pixel-format declaration.
Whole address spans are checked against the 24-bit space before allocation.
AF61 at `0x1002984d0` adds `(run_count8, value8)` pairs; zero run count
means 256. `encode_adaptive` selects RLE only when smaller per 256-byte
chunk, falling back to raw otherwise. This host size policy is explicit and
is not attributed to the vendor. Both preserve every supplied byte.

The contiguous-write decoder validates syntax, addresses and the caller's
output budget before allocating its output; empty streams retain an unknown
address. Complete-command loss requires an external expected length to detect.
There is no USB submission path or user-selectable hardware mode for this module.

`cargo run --release -p dockcap-lab --bin byte_codec_fidelity` verifies raw,
RLE and adaptive round trips. For 4096 input bytes, adaptive output is 128 bytes
for flat data, 4192 for alternating data, and 2160 for mixed data. These are
synthetic byte fixtures, not RGB screenshots, USB throughput or latency results.
The raw fallback prevents the forced-RLE alternating case from expanding to
8288 bytes. Ten focused regressions cover malformed input and format bounds.

See [compression research](compression-research.md) for older and newer
algorithms, primary sources, decoder constraints and the benchmark protocol.

The legacy status-word routing was also narrowed: its top bits classify
Micro/FPGA/ASIC, rather than identifying Ridge. The historical Dell C0/06 STALL
lacks a contemporaneous raw log and authenticated-session identity, so it does
not prove this command family can never work. Current static evidence also does
not establish that it can. Cached filenames containing `raw24` or `codec` are
investigation labels, not proof of RGB24 pixels or codec ownership.

Required before enabling a lossless mode: establish a hardware-decoded format,
prove RGB round trips including extremes, retain bounded payload/cache/queue
behavior and an incompressible-input fallback, then verify physical output and
performance. Smooth motion and all saved display positions remain the baseline.

Primary background: [Synaptics explains host encoding and device decoding](https://www.synaptics.com/products/displaylink-graphics/corporate/how).
The published[2009 protocol investigation](https://floe.butterbrot.org/matrix/hacking/dlnk/echtler2009displaylink.slides.pdf)
contains anAF60 command family matching the newly recovered byte-write shape;
this match does not establish support on this Ridge dock.

During offline analysis the USB dock disappeared from live enumeration. The
previous source80 driver reported an EP02 I/O error, retained its primary and
shutdown failures, reaped all queued transfers (unreaped0), and released its
virtual display. Fresh inventory then showed only the built-in display. No
codec mode, firmware or monitor configuration was changed by this investigation.
The user confirmed that the dock was intentionally unplugged and authorized
continued offline work. Reconnection and fresh device identification are required
before any later hardware validation.

## Validation and cost

Updated workspace gate:199tests passed,2interactive capture tests ignored;
workspace/all-target Clippy with warnings denied and formatting passed. The
release fidelity diagnostic and CLI built. Exhaustive scalar checking compares
4,178,048 band/plane/value combinations with the previous quantization rules.

The single-owner quantizers derive shifts/biases at compile time, preserving
signed rounding without per-coefficient division. Three alternating paired
standalone1440p full-motion runs (60warm samples each) gave median-of-run
medians5.583→4.637ms and p956.685→5.254ms, with output size2,698,064bytes
unchanged. Median process wall0.45→0.40s, userCPU2.17→1.80s, systemCPU0.03s
both. Median peakRSS60,735,488→60,751,872bytes; the16KiB difference does not
establish a memory change. Machine/load were not isolated and agent-token
cost was unmeasured. These are CPU preparation results, not live FPS gains or
quality improvements. The initial table-only refactor had a slower sample;
compile-time power-of-two quantization removed that producing cost before the
final gate. Complete per-run artifacts are retained in
`quality-quant-shift-paired.json` and its referenced run/time files.

## Offline quality-profile study

An independent mathematical model reproduced all 20 existing production
fixture/rounding records before evaluating changed steps. A conservative
chroma-step reduction lowered nearest-model mean absolute channel error on
synthetic photo-like texture from 2.4284 to 1.5931 (maximum 11 to 7), while
modeled strip size increased from 1388 to 1680 bytes. These values model the
pipeline; they are not photographed output or hardware decoder results.

Across 64 deterministic noise strips and 64 high-contrast strips the candidate
had no coefficient-range overflow and a largest modeled strip of 3866 bytes,
under the 4062-byte limit. This sample does not prove every possible strip fits.
More aggressive range-compatible profiles exceeded that byte limit: respecting
coefficient bit widths alone is insufficient. Even the smallest range-compatible
steps retained nonzero reconstruction error. No candidate is called lossless.

The full coefficient arrays, hypothetical decoder words, bounds, fixtures and
limitations are retained outside the product in `quantization-bounded-study.json`
and its reproducible Python model. Firmware acceptance of altered decoder words,
intermediate rounding, total bandwidth and motion costs are unverified. The default validated table remains unchanged. The opt-in candidate has a
separate matched table; exact hardware application of those words is unverified.

## Profile architecture and first trial

Codec code is now under `crates/dockcap-codec/src/`, re-exported by the driver
as `displaylink::codec`. `RidgeProfile` owns the emitted
42 words and all compile-time derived quantizers. There is no mutable global
quality table. `FrameEncoder` owns a fixed profile and its cache; damage resets
preserve that profile. Decoder arm, opening pixels and every subsequent frame
use the selected profile. Session selection is rejected after video activation.
If a strip exceeds 4,062 bytes, the encoder reduces AC magnitudes and packs
it once more with the same tables. All DC values and nonzero positions survive.
Only oversized strips take this extra lossy step. An insufficient frame budget
still fails before USB submission. See the [stress test and bounds](codec-rea-18.md#oversized-strips).

Offline tools moved into `dockcap-lab`, with fixtures and RGB metrics shared
by the real Rust encoder comparison. Both profiles retain the one-blue-code
collision. Nearest-model actual Rust results:

| Fixture | Balanced MAE / bytes | Chroma detail MAE / bytes |
| --- | --- | --- |
| Fine colour edges | 3.0417 / 2830 | 1.5000 / 3182 |
| Synthetic photo-like texture | 2.4284 / 1388 | 1.5931 / 1680 |
| Deterministic noise | 3.0524 / 3168 | 1.5928 / 3600 |

Three alternating paired 1440p full-motion CPU runs (60 warm samples each)
gave median-of-run medians 4.455 vs 4.480 ms; p95 5.081 vs 4.718 ms and p99
5.149 vs 5.205 ms. Encoded frame bytes increased 2,698,064 to 3,009,168 (+11.53%).
Median process wall was 0.38 s for both; user CPU 1.75 vs 1.72 s and system CPU
0.02 s for both. Peak RSS medians were 60,751,872 vs 61,456,384 bytes. These
small samples were not taken on an isolated machine; they do not establish a
CPU speedup, leak rate or panel frame rate. Agent token cost was unmeasured.
No fresh before/after refactor performance claim is made: the copied historical
benchmark executable was not established as the matching baseline source.

The first live startup failed waiting for authenticated control reply 0x16/0x2e
counter 125, before the new decoder arm was submitted. The source was released
with zero unreaped USB transfers. A second startup created source 82, restored
the exact saved topology and reached successful frame completions. The user subsequently confirmed smooth output with passable quality, about the
same as before. This establishes a functioning desktop during this trial, not
that the hardware applied the intended quantizers or a perceptual quality win. This
manual restart requirement explains why plugging the dock in alone did not
produce the virtual desktop; automatic startup/reconnect remains unfinished.

Current validation: 201 workspace tests passed, 2 interactive tests ignored;
workspace/all-target Clippy with warnings denied and formatting passed. The
original configuration SHA256 golden still passes; existing cache, parallel
refresh, overlap and opening regressions now exercise both profiles. Lab
comparison, byte fidelity and a relocated one-cycle Balanced soak smoke passed.
No new long-duration candidate-profile leak proof is claimed.

## Trial decision: chroma detail did not produce a clear visual win

User observation: “about the same, smooth but color and quality not superb,
still passable.” Keep the candidate opt-in. Offline RGB error improvements did
not translate into a user-observed improvement on this setup. The current live
stream is retained to avoid another display teardown just to change a table.
The next normal start should use the default `balanced` unless explicitly
continuing the experiment: the measured extra encoded bytes have no established
perceptual benefit here.

Two unresolved explanations must remain distinct. The dock may not apply the
new quantization configuration as the mathematical decoder assumes; physical
coefficient behavior has not been measured. Separately, the visible desktop
is rendered at 4608x2592, captured at 2560x1440, and displayed on a 3840x2160
panel. The source and capture sizes follow the actual `DesktopMode` and capture
configuration; this is not a 4K pixel stream. Even an exact codec cannot restore
detail discarded before encoding. The television's scaling/filtering and colour
settings have not been inspected, so the relative contributions remain unknown.

A controlled native-4K60 comparison can keep the 2304x1296 logical desktop and
exact saved layout while changing physical transport resolution. That tests the
resolution hypothesis with the known motion tradeoff. It requires selecting an
advertised 60 Hz timing and verifying visible output; it is not equivalent to
proving a new codec. No monitor size, timing, layout or picture controls were
changed merely to record this feedback.

## Native 4K60 comparison

The user explicitly selected a native-4K60 comparison after the inconclusive
1440p120 colour-detail trial. Source 82 stopped cleanly: dock shutdown was
acknowledged, no sink errors/unreadable frames/callback panics were reported,
and fresh capture inventory confirmed its removal. Source 83 then started with
physical/capture dimensions 3840x2160 and refresh 567000000/9450000 = 60 Hz.
The source canvas remains 4608x2592 for 2304x1296 logical points. The same
`chroma-detail` profile and changed-region policy remain selected, and the saved
arrangement was restored. No television picture settings were changed.

The source-to-capture downsample remains; the transport now carries the panel's
native pixel dimensions. This removes the need for the previous 1440p image to
fill a 4K panel. Resolution and refresh change together in this comparison,
so image sharpness and motion must be evaluated separately. Successful USB
completion is observed. The user confirmed “Clearly sharper; motion acceptable.”
No throughput conclusion
is drawn from idle-screen intervals reporting zero new updates.

Local runtime evidence: `rust-live-chroma-detail-4k60.log`. This is a runtime
configuration experiment, not a source change or a new test-suite run.

## Accepted setup

The user accepted native 4K60 as clearly sharper with acceptable motion. Keep
source 83 running with `chroma-detail`, damage updates, a 60 FPS capture cap,
2304x1296 logical sizing, 4608x2592 backing pixels and 3840x2160 transport.
The stored monitor arrangement remains Mac (0,0), Acer (1512,0), Gigabyte
(-2304,-509). The saved layout store continues to own positions; no personal
reconfiguration helper is used.

This comparison supports transport resolution/scaling as a contributor to the
previous softness. It does not isolate panel filtering, prove hardware quantizer
behavior, or establish a codec-only quality gain. The profile remains opt-in and
lossy; the library/CLI default stays `balanced`. This is a preferred recipe for
the tested setup, not a new automatic-start or universal monitor default.

To reproduce after fresh USB identification:

```text
dockcap displaylink drive REGISTRY_ID 1 --seconds 0 --fps 60 --refresh 60 --hidpi-width 2304 --updates damage --codec-profile chroma-detail
```
