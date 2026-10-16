# Compression research for the Rust DisplayLink driver

Research date: 2026-10-16. Dock intentionally unplugged; offline work only.
This compares algorithm theory and target applicability, not measured codec
rankings. No new dependency, receiver firmware or production wire format is enabled.

## Findings

| Family | Useful mechanism | Applicability to this driver |
| --- | --- | --- |
| Native AF60/AF61 raw/RLE | Exact bytes, repeated-value runs, per-chunk raw fallback | Reconstructed offline from the supplied vendor artifact. Ridge transport and full RGB pixel layout remain unknown. First compatibility lead, not an enabled video mode. |
| QOI (2021) / QOIR | Small colour cache, pixel differences and runs; QOIR adds independent tiles and LZ4 | Good fast-lossless reference designs and independent benchmark baselines. The Dell has no established QOI/QOIR decoder. QOIR is explicitly experimental. |
| JPEG-LS / LOCO-I (1990s) | Local prediction, context modeling, run coding and Golomb-style residual coding | Useful theory for exact image coding; requires a matching decoder. Near-lossless settings must not be confused with lossless. |
| PNG filtering (1996) + dictionary compression | Reversible left/up/Paeth prediction before compression | Useful baseline for spatial redundancy and exactness. Pre-filtered bytes cannot be sent to the existing decoder without an inverse-filter path. |
| LZ4 and temporal residuals | Byte matches; XOR/subtraction against a retained frame can expose redundancy | Suitable software-receiver experiment. Requires receiver state and decoding support. Compressing then expanding on the Mac does not save USB bandwidth. |
| JPEG XL modular lossless | Dedicated lossless representation; useful compression-ratio baseline | Worth benchmarking offline, but this project has no latency/memory measurements and the Dell has no established decoder for it. |
| VNC ZRLE / Tight; RDP ClearCodec | Tiles, palettes, runs, fills and explicit cache identity | Adopt applicable host scheduling/cache ownership principles. CopyRect, palettes, glyph references or progressive corrections require actual receiver protocol support. |
| DSC / JPEG XS | Low latency, bounded buffering, display-oriented rate/quality allocation | Study latency and rate control. Visually lossless is not the same guarantee as bit-exact RGB, and no compatible input path is established on this dock. |

The most useful near-term work is to establish a native full-colour raw/RLE
path or a supported higher-quality Ridge quantization configuration. Preserve
unchanged regions, bound in-flight state, and choose compression only when it
helps the complete encoded representation. Content classification alone cannot
create a missing decoder feature. A stationary refresh using the same lossy
coefficients cannot recover discarded detail; correction requires supported
higher-precision pixels or residual semantics.

An RGB565 raw/RLE path preserves its 16-bit input but discards source RGB888
precision during packing. It is therefore not a solution to exact 8-bit RGB.
The public Vino RFC describes such a path and incomplete hardware verification;
its comments are not proof of acceptance by this Dell/Ridge device. The existing
pinned Vino source remains unchanged, and GPL implementation bodies are not
copied into this MIT project.

## Sources and evidence quality

Technical conclusions above use specifications, author repositories or original
papers. Reddit and compression forums were searched for discovery; their
speed/ratio claims are not accepted as results for this project.

- [QOI specification](https://qoiformat.org/qoi-specification.pdf): RGB/RGBA lossless operations.
- [QOIR author repository](https://github.com/nigeltao/qoir) and [format](https://github.com/nigeltao/qoir/blob/main/doc/qoir_file_format.md): independent 64x64 tiles, literal/ops/LZ4 alternatives, explicit decoded bounds.
- [LOCO-I / JPEG-LS original HP report](https://shiftleft.com/mirrors/www.hpl.hp.com/techreports/1999/HPL-1999-3.pdf): mirror of the original 1999 paper, not a secondary algorithm description.
- [PNG filter specification](https://www.w3.org/TR/PNG-Filters.html): original 1996 specification.
- [LZ4 block specification](https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md).
- [JPEG committee JPEG XL overview](https://jpeg.org/jpegxl/index.html).
- [RFB protocol specification](https://github.com/rfbproto/rfbproto/blob/master/rfbproto.rst): ZRLE tiles/palettes/runs and ordered stream state.
- [Microsoft ClearCodec stream specification](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6c8a114-eaba-489f-9626-f41ad27a19b1): explicit glyph storage, sequence and reset semantics.
- [VESA display compression](https://vesa.org/vesa-display-compression-codecs/) and [JPEG XS committee overview](https://jpeg.org/jpegxs/).
- [Vino author RFC](https://patchew.org/linux/20260617151249.2937-1-mike@fireburn.co.uk/): RGB565 raw/RLE and stated validation limits. Multi-version thread content must not be treated as one released implementation.

Discovery examples: [Reddit QOIR discussion](https://www.reddit.com/r/compression/comments/1wqjnic/qoir_codec_implementation_qoi_lz4_inspired/) and
[encode.su QOI thread](https://encode.su/threads/3753-QOI-%28Quite-OK-Image-format%29-lossless-image-compression-to-PNG-size).
These supply leads, not verified performance evidence. No matching source for
the ambiguous name “Sharbix” was identified.

## Required experiment

Use the same exact RGB fixture set (text, coloured edges, photos, scrolling,
video-like motion and deterministic noise). Check byte-exact reconstruction
before timing. Measure encoded size including framing, warm and cold encoder
latency (p50/p95/p99), CPU time, peak memory, allocation churn and retained state.
At 60/120 updates per second the frame periods are 16.67/8.33 ms; the encoder
has only part of that budget. Do not use a still-image throughput number as
proof of real display latency or sustained USB delivery. No broad comparative
codec benchmark has been completed yet.
