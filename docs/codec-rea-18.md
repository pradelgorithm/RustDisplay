# Ridge codebooks in DisplayLink Manager 18.0.13

The ARM64 image contains compact counts that expand to **all 235 words of
RustDisplay's five Wide decoder tables**. Two tables share a count vector,
so there are four distinct matches. A second family increases the three
coefficient magnitude ceilings from 9/10/10 to 11/12/12 bits.

The practical result for the existing 8-bit encoder is that **neither profile
clips at its magnitude limits**. Widening the codebooks alone would preserve
the same quantized values. For higher fidelity, investigate quantizer selection
and strip size control first. No live mode or decoder configuration changed
as part of this analysis.

## Reproduce offline

The input is the local `DisplayLinkUserAgent` executable. Keep the binary
and disassembly outside the repository. The Rust lab command accepts a
regular file up to 64 MiB and prints JSON with match counts and the first
eight file offsets per pattern. It never loads the file as code or opens USB.

```sh
work=$(mktemp -d)
agent="/Applications/DisplayLink Manager.app/Contents/MacOS/DisplayLinkUserAgent"
lipo "$agent" -thin arm64 -output "$work/agent.arm64"
shasum -a 256 "$work/agent.arm64"
cargo run --locked --release -p dockcap-lab --bin codec_scan -- "$work/agent.arm64"
cargo run --locked --release -p dockcap-lab --bin codec_compare -- --iterations 120
cargo test --locked -p dockcap-lab --bin codec_scan
cargo test --locked -p dockcap-codec haar::strip::tests
```

The analyzed slice was 7,203,072 bytes, SHA-256
`ae20024a940a0fd9c2ee04761e07fb1ca5df605f2a5b1066b59f551b488b994b`.
Use [REA 7.1.0 at 156f97d](https://github.com/morluto/rea/commit/156f97d6ec59018effa5b22f8273e38387599fcf)
with Node 24.22.1. From a built REA checkout in the same shell, reproduce
the image mapping and function boundaries, then use Apple's disassembler
to inspect the instructions within those ranges.

```sh
node scripts/rea.mjs inspect-macho "$work/agent.arm64" --detail complete --json > "$work/image.json"
for offset in 0 4096 8192 12288 16384; do
  node scripts/rea.mjs inspect-macho-function-starts "$work/agent.arm64" \
    --kind starts --offset "$offset" --limit 4096 --json > "$work/starts-$offset.json"
done
otool -arch arm64 -tvV "$agent" > "$work/agent.S"
```

REA mapped 18,294 unique starts. The constants are in `__TEXT,__const`.
Add `0x100000000` to the thin-file offsets below for unslid virtual addresses
in this slice. All instruction addresses below are already virtual addresses.
The REA evidence IDs for the image and the two pages covering the cited
functions are included for provenance.

| REA output | Evidence ID |
| --- | --- |
| Image | `ev_34d27fc8d9c030d565b0b56ea69f3dc3954732f34ae6d14c3d371abd8fb60300` |
| Starts 4096 | `ev_f00124ef209264e4d7d4dd7fe911fbf027b566cb73e41f67814e2a8804933a48` |
| Starts 8192 | `ev_09788f777fef5b140b9ad69ed61b80c26bd010e441d953de9fc81b85bdb1e0a7` |

## What matches

| Rust table or candidate | Count bytes | File offset | Symbols |
| --- | ---: | --- | ---: |
| 0, magnitude 9 | 36 | `0x47fd8e` | 1,023 |
| 1 and 2, magnitude 10 | 40 | `0x47fdb2` | 2,047 |
| 3, shorter extent tree | 18 | `0x47fdda` | 32 |
| 4, longer extent tree | 30 | `0x47fdec` | 256 |
| Candidate magnitude 11 | 44 | `0x47fd32` | 4,095 |
| Candidate magnitude 12 | 48 | `0x47fd5e` | 8,191 |

Each vector occurs once. Each little-endian 16-bit entry counts symbols
at a given bit length starting at one. The lab generates these counts
from RustDisplay's grammar. At each length it doubles the previous
exclusive code limit and adds the count. For populated lengths after the
first, the two parts of the decoder table store that limit and the limit
minus cumulative symbols. The lab checks all 47 words per table against
`video::decoder_configuration` before reporting matches.

None of the five complete 188-byte expanded payloads occurred literally.
Neither profile's 84-byte quantizer block occurred literally. These searches
cannot rule out runtime generation or an alternate representation.

## How the executable selects tables

- Initializer `0x10014299c` builds vectors from these constants, including
  repeat uses of the 10- and 12-bit counts. Some final entries are immediate
  stores. At `0x10014078c`, zero in argument register `w1` selects 9/10/10
  and nonzero selects 11/12/12. Two other flags independently select the
  final trees. With both flags clear the final trees match RustDisplay.
  The five vectors go to `0x100141c5c` at `0x100140870`.
- Dispatcher `0x100140c7c` also routes to these families. Two callers
  (`0x1001d9c48`, `0x10020183c`) derive the wider choice from nonzero
  state at object offsets `+0x590` and `+0x55c` respectively. The update
  at `0x1001db678` checks for a value above 24 in results from virtual slot
  `+0x48`, skips state 2 and can write the Boolean at `0x1001db818`.
  A similar check occurs at `0x100203324`. A bits-per-pixel interpretation
  is plausible. The field's unit and device capability source remain open.
- Separately, two routines with an unexpected-codec-type diagnostic
  (`0x100127814`, `0x1001276e0`) accept type values 0 through 4.
  The selector pairs in that order are (0,0), (0,1), (1,1), (2,2), (1,1).
  Caller `0x100162564` forwards them to `0x100160dcc`. The first selector
  applies to input offsets `+0x48`, `+0x60`, `+0x30` and the second to
  `+0x00`, `+0x18`. These are call groups, independent of the table order
  in the scan. Type 4 also has a separate construction branch.
- In `0x100127950`, selector 1 leads to canonical code assignment at
  `0x100127cdc` and bit reversal at `0x100127d6c`. The Rust test
  `coefficient_tokens_follow_canonical_length_order` checks all 3,070
  tokens against canonical enumeration with RustDisplay's signed order.
  The signed order and complete vendor wire format still need an independent
  reference stream. The other selectors have no assigned wire names here.

Five type values do not establish five usable dock codecs. The connection
between the type selector, vector selection and negotiated receiver state
has yet to be traced. There is no evidence here for enabling HDR, lossless RGB
or a standard video codec on the Dell.

## What would improve image quality

The regression test `eight_bit_profiles_fit_current_magnitude_limits_without_clipping`
bounds all AC bands and consecutive DC differences for both profiles. Luma
samples span 0 through 255, and color differences span −255 through 255.
Each AC value subtracts equal halves of a 64-, 16- or 4-pixel area. Applying
the current monotone quantizers to both extrema gives at most 510 for luma
AC and 1,020 for chroma AC or DC differences. The ceilings are 511 and 1,023.
With quantization disabled, chroma DC differences can reach 32,640, beyond
even the wider candidate's 4,095 limit.

The nearest-rounding software inverse gave the following results on 64×16
synthetic strips. Error is mean absolute BGR channel error in 8-bit units.

| Fixture | Balanced bytes | Chroma Detail bytes | Balanced error | Chroma Detail error |
| --- | ---: | ---: | ---: | ---: |
| Fine color edges | 2,830 | 3,182 | 3.042 | 1.500 |
| Photo-like texture | 1,388 | 1,680 | 2.428 | 1.593 |
| Noise | 3,168 | 3,600 | 3.052 | 1.593 |

Both profiles encode black and a one-code blue change at (2,0) identically.
Actual receiver rounding and visible output were outside this offline test.

With 11/12/12 ceilings the mathematical AC row
bound grows from 3,654 to 4,410 bytes, exceeding the current 4,096-byte
scratch buffer. A future experiment needs bounded packing and an understood
receiver fallback before any USB trial. A monitor's EDID alone cannot
establish the dock decoder's capabilities.

## Quality curve

REA 7.1.0 at `7fe2d97` placed the functions below in the same ARM64 slice.
The function-start query establishes boundaries. Instruction references and
arithmetic come from the disassembly. Repeat the queries in the REA checkout.

```sh
node scripts/rea.mjs inspect-macho-function-starts "$work/agent.arm64" --kind starts --offset 6675 --limit 166 --json
node scripts/rea.mjs inspect-macho-function-starts "$work/agent.arm64" --kind starts --offset 5791 --limit 2 --json
```

| Query | Evidence ID |
| --- | --- |
| Quality | `ev_e9521ae3a99dbd564b78daf6762eeb34f0f864d0a1c7539b86800f36f6fbd875` |
| Strip packing | `ev_744071e38f2d0aaa49637c38118163bf76f376dd1d88e928883ff79876fe4752` |

The loop at `0x10014089c` calls `0x100140e24` with an index below 256.
Calls at `0x100140ea4` and `0x100140ecc` each ask `0x10014e23c` for
12 unsigned 16-bit values. The branch at `0x100140fb0` keeps the two sets
without the alternate scaling. The offline model takes that branch, with
quality remapping and the alternate DC rule off. It excludes zero, which
has its own sentinel values at `0x10014e498`.

For positive input q, set t = (255 − q) / 255. One set uses endpoints
16 and 256. The other multiplies both by 2^(3t) and truncates. The generator
interpolates between endpoints raised to −0.573, then applies the reciprocal
exponent. The offline model assigns the first set to luma and the second to
both chroma planes. Receiver behavior and which branch the Dell uses remain
unverified.

Run the following in RustDisplay. Each line reports one quality input,
the two sets of steps, matching Rust profiles and four synthetic strips.

```sh
cargo run --locked --release -p dockcap-lab --bin codec_curve
cargo test --locked -p dockcap-lab --bin codec_curve
```

Exactly **254 and 255** reproduce all 36 Balanced step words. These are the
only positive inputs on this branch whose steps are all powers of two. None
matches Chroma Detail. The model reproduces the Balanced encoder's strip
lengths and nearest inverse pixels on all 11 fixtures at 255. For other steps
it extends RustDisplay's signed rounding and length calculations. This is a
prediction, with no table upload or automatic profile switch.

| Quality input | Texture bytes | Texture MAE | Fine color edge bytes | Edge MAE |
| ---: | ---: | ---: | ---: | ---: |
| 255 | 1388 | 2.428 | 2830 | 3.042 |
| 240 | 1298 | 2.711 | 2766 | 3.500 |
| 224 | 1158 | 3.074 | 2766 | 4.417 |
| 192 | 968 | 3.638 | 2362 | 6.375 |

A second lead is refinement after motion stops. The executable has separate
counters for healing, new and copied traffic around `0x10014cbf0`.
Checks at `0x1001513a4` and `0x1001513b0` lead to a healing quality diagnostic.
There is also an unimplemented queue path at `0x1000f695c`. These clues leave
per-strip signaling and device support unresolved. RustDisplay's current idle
replay repeats acknowledged bytes at the same quality.

## Oversized strips

At `0x1001133fc` the packer compares the unsigned length against 0xfde
(4,062). The higher branch at `0x100113400` advances to the next entry.
The normal path adds a two-byte length and rounds the accumulated body to
16 bytes against a 4,064-byte limit. This observation leaves upstream handling
of oversized inputs open.

RustDisplay independently retries an oversized 64×16 strip once. The
encoder moves selected AC magnitudes just below powers of two, favoring
small changes weighted by quantizer step and Haar support. It counts full
16-bit words saved in each AC row separately. If five bounded scans cannot
recover the needed space, an absolute AC ceiling of 15 limits each coefficient
to nine bits. Two aligned rows of at most 1,702 bytes each, 198 bytes for
the main stream and 18 bytes of framing fit in 3,620 bytes. The normal path
preserves original bytes. Decoder tables, DC predictions and extents stay fixed.

```sh
cargo test --locked -p dockcap-codec haar::strip::rate
cargo test --locked -p dockcap-lab --bin codec_compare
cargo run --locked --release -p dockcap-lab --bin codec_compare -- --iterations 120
```

Among 1,000 deterministic saturated RGB noise strips, six Chroma Detail
first passes and zero Balanced first passes exceeded the limit. All fit
after the change. Strip 649 shrank from 4,094 to 4,062 bytes. The maximum
channel error against the input was 2 out of 255 under both software rounding
models. This synthetic stress case establishes neither the frequency on real
desktops nor any connection to a monitor losing signal.

## Related finding in the display settings

[REA 7.1.0 at 7fe2d97](https://github.com/morluto/rea/commit/7fe2d974fb1309bec001b02a79dd96137aa1599c)
locates function start 1220 at `0x100036df4` in the same ARM64 image.
The single-entry query produced
`ev_c8669f556298ce57817bee33ea68da7aa746446c62a11772cff1edbda1ccce68`.

```sh
node scripts/rea.mjs inspect-macho-function-starts "$work/agent.arm64" --kind starts --offset 1220 --limit 1 --json
grep -E '^00000001000(370b0|370c8|3fe00|40278)' "$work/agent.S"
```

The first two instructions reference the additional HiDPI setting and
its description naming 3008 and 2560 widths. The other two reference
`EnableLargeHiDPIModes`. These references establish a user-facing option.
They give no proof of the vendor's mode selection algorithm or new receiver
codecs. RustDisplay derives its [desktop sizes](usage.md#desktop-size)
independently from the selected timing, exact aspect ratio and frame budget.

## Strip storage and bounded work

[REA at 0a8b281](https://github.com/morluto/rea/commit/0a8b2818e7554791a85291523db6e009b16399ac)
locates two consumers in the same ARM64 slice. The query produces
`ev_4605f45c24c0df74ba36ee3e8f85c720e6ae05e930a8ace2b20aa3ceecae7345`.

```sh
node scripts/rea.mjs inspect-macho-function-starts "$work/agent.arm64" --kind starts --offset 5780 --limit 13 --json
```

In `0x100112e68` the loop at `0x10011300c` reads a 16-bit length at
base + 16 + index × 8192. It forwards the following payload and length,
advances by 8192 at `0x100113050` and checks the range end and remaining
count. The packer at `0x100113300` uses the same stride and offset at
`0x1001133b0` and `0x1001133e8`, then checks the 4062-byte limit. This
establishes the indexed access pattern, leaving actual pool size and
residency unknown. Reserving 8,100 full slots would consume 63.3 MiB at
4K before other state. RustDisplay instead accounts for actual retained
buffer capacity and keeps conservative worst-case admission. The compact
flat-color representation is an independent optimization. See
[measurements](encoder-performance.md#compact-tile-cache-and-bounded-reuse-2026-12-16).
