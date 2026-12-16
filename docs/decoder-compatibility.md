# Decoder compatibility investigation

RustDisplay must encode a format accepted by the receiver in the dock. An offline Rust encoder/decoder round trip establishes local correctness, not that a physical dock implements that format. A portable implementation must keep those claims separate for each device, firmware and negotiated protocol.

## Newer codebook evidence

The [18.0.13 REA analysis](codec-rea-18.md) matches compact code-length
counts to all five Wide tables and identifies a selectable wider family.
The earlier factory trace below uses a different executable. Its addresses
and routing values are specific to that artifact.

## Earlier factory investigation

The factory investigation used the extracted ARM64 Mach-O `DisplayLinkUserAgent-arm64`, SHA-256 `67da2844993685d87eef41f959a9398df50df44331d2b76bc8666304ea08eaeb`. Local analysis artifacts are retained in the external `displaylink-protocol-analysis/` evidence directory. They are outside the project dependencies.

This follow-up is offline static analysis with Ghidra 12.1.4 through REA. It does not run the vendor application, touch USB, modify firmware, or change the working desktop. Decompiled types and parameter names are hypotheses; indirect calls and the distinction between head management and pixel encoding require explicit provenance.

## What the actual factory establishes

The retained provenance chain is device factory `0x100167a74` → constructor `0x10016bf24` → factory vtable `0x1005378f8`, slot `+0x10` → `0x1001b7218`. The first two normalized observations are retained as:

- `lossless2-actual-factory-constructor.json`, Evidence `ev_90796dfcdd5a3feca7a1a48e4971fe037dbe59aaca0195d1df89cf9c5ae71343`.
- `lossless2-actual-factory-vtable.json`, Evidence `ev_80f7eeb08fd80119f1dbff59ba2ac9586145a6b30e17070c92e031a8e654c7b4`.
- `lossless2-actual-render-create.json`, Evidence `ev_2b0f30f3ea350ae8399194d4bc8796db11566e660bf6da5520b725e954210040`; readable companion `lossless2-actual-render-create.c`.

Despite the historical filenames containing “render” or “codec,” those labels do not establish the returned object's semantic role.

At `0x1001b7218`, the observed branch predicates are:

| Predicate | Returned object vtable | Established meaning |
|---|---|---|
| Config byte `+0x38 == 1`, fifth recovered parameter non-null, config byte `+0x0d > 1` | `0x10053b4d0` | Conditional multi-head-related route; precise config field names unknown |
| Otherwise factory route byte `+0x18` equals `2` or `3` | `0x10053b2f8` | Alternative head-management route; byte values are not established codec IDs |
| Other route byte | `0x100539d18` | Default head-management route |

The retained machine-code listing `useragent-arm64-disassembly.txt` makes the head-management interpretation concrete:

- `0x1001dfdb4` (lines 489218–489353) creates a set-like object, traverses referenced objects, compares IDs returned through virtual slot `+0x40`, and adjusts membership. It does not establish a pixel transform.
- `0x1001ec7f8` (starting line 502163) traverses tree nodes and sums membership bytes. A different factory branch does not by itself denote a different wire codec.
- `0x1001f4260` (starting line 509997) enumerates referenced objects and matches the requested ID through virtual slot `+0x40` before a further predicate.
- `0x1001f4a30` (lines 510497–510579) sums per-object virtual `+0x98` results, tests a byte at object offset `+0x18`, and chooses an outer virtual `+0x10` or `+0x18` operation. The predicate helper `0x1001f4b60` begins with virtual `+0xa8`. These observations establish routing and selection mechanics; the user-facing names of the conditions remain unknown.

These are static observations and bounded role inferences, not evidence of runtime branch selection on the Dell.

The config pointer and route byte originate in `0x10016bf24`; device/firmware applicability still requires their producing parser and callers to be traced. These predicates must not be exposed as arbitrary user-selectable “lossless modes.”

The accepted production path remains lossy; see [image fidelity](image-fidelity.md) for the established limits.

## Next proof boundary

The next useful trace is from a confirmed pixel-submission/encoder entry to the producer of its format and quantizer configuration, with actual device capability bytes attributed to that choice. Head enumeration alone does not answer it. For each proposed alternate mode, retain:

1. Receiver identity and firmware/protocol facts, including explicit unknowns.
2. The capability parser and exact branch selecting that mode.
3. Encoder entry, decoder configuration, framing and payload byte semantics.
4. Bounded software round-trip tests and malformed-input rejection.
5. A deliberate physical test, including image fidelity and recovery to the known working mode.

No new raw, compressed-lossless, RGB888, QOI, LZ4, HEVC or AV1 receiver compatibility is established by this follow-up. No firmware modification is proposed. The existing AF60/AF61 offline byte primitives remain experimental and must not enter the modern dock's production stream based on their existence in a multi-generation vendor binary.

## Contribution boundary

Keep platform capture and USB backends separate from pure Rust wire encoding, bounded decoding and capability interpretation. Device acceptance should be evidence-backed and fail closed for unknown combinations. A Windows backend can reuse portable protocol facts and tests; this investigation neither implements Windows capture/USB nor proves a second dongle model. Public fixtures should be synthetic or independently redistributable, with proprietary binaries and decompiler databases kept outside the repository.

## Fresh REA operation result

A single fresh `open_binary` call succeeded and confirmed the artifact identity (`compat3-native-open.json`). Three `read_bytes` requests for the returned vtables and four `procedure_pseudo_code` requests were queued, but default Ghidra analysis did not finish within approximately five minutes; **none of those requested normalized results was produced**. The Ghidra log contains unsupported Objective-C type encoding and `ObjcMessageAnalyzer` `ArrayIndexOutOfBoundsException` diagnostics. Those diagnostics do not establish the cause of the delay or invalidate the retained earlier evidence.

The attempt was cancelled without a second import or provider configuration change. The owned launcher and remaining owned JVM process group were stopped, process-group absence was checked, and its private temporary project was removed. Logs and ownership evidence were retained as `compat3-cancelled-ghidra.log`, `compat3-cancelled-script.log`, `compat3-cancelled-ownership.json`, and `compat3-analysis-status.json`. The method discussion above therefore relies on the cited retained machine-code listing and existing Evidence, not successful fresh decompilation.
