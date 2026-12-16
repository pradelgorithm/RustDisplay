# DisplayLink Rust reconstruction

Objective: drive the connected DisplayLink dock on macOS with Rust protocol code,
without loading or calling DisplayLink's executable or a vendor SDK. This is an
ongoing reconstruction, not a complete independent display driver.

## Evidence and scope

Source: `DisplayLink Manager Graphics Connectivity17.0-EXE.pkg`, containing
Manager **17.0.24**. The filename alone does not identify the bundle version.
The package was extracted with `pkgutil --expand-full`, without running its scripts.
The source executable is `Contents/MacOS/DisplayLinkUserAgent`.
Hashes, ARM64 slice identity and original analysis anchors are recorded in
[displaylink-evidence.json](displaylink-evidence.json).

REA `inspect_macho` returned Evidence
`ev_f4138bb63261830efedc24dc941899be28b70dbb9e41ba4740f66529cd5d3822`.
The instruction-level findings below were obtained separately with macOS
`otool -arch arm64 -tvV`. They are static observations and interpretations,
not claims that the driver was executed. Later focused Ghidra decompilation
through REA corroborated the TRANS constructor and firmware-descriptor decoder.
Those Evidence IDs and limitations are included in the JSON index.

The `.pkg` contains four ELLA firmware containers:

| File | Bytes | TLV offset | Eight-byte ID |
| --- | ---: | ---: | --- |
| `ridge-dock-release.spkg` | 900208 | `0x30b0` | `RidgeDoc` |
| `ella-dock-release.spkg` | 623104 | `0x5fc0` | `EllaDock` |
| `navarro-dock-release.spkg` | 1808288 | `0x000c` | `NavaDock` |
| `firefly-monitor-release.spkg` | 365424 | `0x2c30` | `FflyMoni` |

The firmware payloads are opaque. Their compression, encryption, instruction set,
entry points, signature validity and safe update procedure have not been established.
An ID match alone does not establish that flashing an image is appropriate.
Vendor binaries and firmware are not copied into this repository.

### December 2026 comparison with DisplayLink Manager 18.0.13

REA `inspect-macho` on the installed agent and the local RustDisplay release
build found the following imports. The comparison covers static references.
It cannot establish which paths ran, USB command order or a working video link.

| Capability | DisplayLinkUserAgent | RustDisplay |
| --- | --- | --- |
| Display reconfiguration callbacks | `CGDisplayRegisterReconfigurationCallback` | Same import in dockcap |
| Screen capture | Preflight and request | Preflight in both binaries, request in the menu |
| Frame status and dirty rectangles | Both ScreenCaptureKit keys | Both keys in dockcap |
| Virtual displays | Direct class imports | Dynamic class lookup |
| Device discovery and GPU | `IOServiceAddMatchingNotification`, `MTLCreateSystemDefaultDevice` | Neither import in the two binaries. The current driver polls and encodes on CPU. |

REA evidence for this comparison, specific to these builds:

- DisplayLinkUserAgent 18.0.13 `ev_590802dc1003611c90e5197c8d0d41f15abea9a9cc374b4e144b73e63d0d6fc7`
- dockcap `ev_54fb62160249302caffb804f0de5c82126547f7191f3c51400e0c84d749e9757`
- dockcap-menubar `ev_d67ceec5a6bad8724a063c5ca12e2cc32e3969c4201028cc1f6d7fadc61b3c3a`

On the Dell 17e9:6013, connector 1 returned a valid M28U EDID. The user
reported no signal with the prior RustDisplay desktop at 4K60, its direct
1440p60 red pattern, and DisplayLink Manager at 4K60 and 1080p60. The pattern
uses generated pixels and does not depend on desktop capture. macOS listing
the display as online cannot confirm that the panel received video.

Two guard conditions now have regression tests. A fresh presence probe clears
old EDID readiness. A set-mode request (0x48/0x22) requires an authenticated
0x14/0x22 reply with the matching counter and at least 22 bytes. Trailing
padding is not a link-status field.

Later in the same session only connector 0 returned the M28U's 384-byte EDID.
A direct red test on connector 0 at 1440p120 received the expected mode reply
and the dock acknowledged shutdown. The updated menu then selected connector 0
automatically, restored the previous three-screen arrangement and completed the
first desktop transfer at 4K60 in 13.6 seconds. The user still reported
no signal on the panel.

The follow-up build restores the Ridge sink to its idle state before each
initial output probe and times the two closing markers from the mode request
at 123 and 125 ms. The protocol comparison used the Vino
[output recovery sequence](https://github.com/FireBurn/Vino/blob/main/drivers/gpu/drm/vino/drm_sink/bracket.rs)
and [timing constants](https://github.com/FireBurn/Vino/blob/main/drivers/gpu/drm/vino/drm_sink.rs).
On restart the dock acknowledged both pre-probe sequences. Connector 0
returned the M28U again and the first desktop transfer completed in 12.3 s.
The macOS display ID changed from 23 to 24. The derived virtual serial and
all three screen positions matched across the restart.

### M28U DisplayPort reconnect and signal check

After the dock reconnected on another USB bus, the old transfer ended with
`0xe00002ed` (device unresponsive). The first new session missed a
`0x16/0x2e` reply. The manager retried with the new registry ID, rediscovered
the M28U on output 0, restored the three-screen arrangement and completed
the first transfer after 13.7 seconds. The panel still reported **No Signal**.

| Test on output 0 | Host observation | Panel observation |
| --- | --- | --- |
| 4K60 desktop, Chroma Detail, changed regions | Red, green and blue samples verified on the virtual desktop. USB completions continued. | No Signal or standby |
| Direct 4K60 color cycle, Balanced, explicit output 0, EDID offset `0x36` | Single-output discovery read 384 EDID bytes. The dock acknowledged the mode and completed repeated full frames. | No Signal or standby |

The direct test bypassed the virtual desktop, capture, region selection and
the automatic sweep of the second output. None is required to reproduce this
failure. An acknowledged mode and a positive presence probe cannot establish
DisplayPort link training. A direct Mac-to-monitor connection and a known-good
DisplayPort cable are useful independent controls. Keep the dock powered and
connected when storage is mounted through it.

### Native and virtual routing

The same panel appeared over the native DisplayPort path and in the Dell
dock's EDID probe. Later the native display changed and the M28U remained
on the dock. A retry completed on the host while the monitor stayed black.
The tester subsequently reported that reconnecting restored the picture.
These observations do not isolate a faulty cable, a link reset or a driver
change as the cause.

The failing request was the first `0x2e` marker after the mode request.
The dock acknowledged mode 212, status 213 and `0x2f` 214. The driver sent
`0x2e` state 0 at counter 215, scheduled 9 ms after the mode request.
No matching reply was observed within the normal 64 ms wait. Older logs
cannot distinguish a late reply from silence or an unrelated response.
The 381–384 ms status timings during discovery include host-side work
and do not establish the cause of the marker timeout.

The diagnostic build logs both opening and closing markers relative to the
mode request. If a paired `0x16/0x2e` reply is missing, the driver spends
up to the remainder of 500 ms from request start listening for a late match.
It sends no additional command during this observation. The original failure
still terminates the session, even on a late match. Each reply summary prints
at most eight headers and the count of any additional replies.

Routing guard: before creating a virtual display, the driver reads the EDIDs of
live native DisplayPort sinks from the registry and refuses (event
`native_output`) when one is the same individual monitor as the dock output.
"Same" means the same model bytes and a usable EDID serial; a placeholder serial
never matches, so two identical models are never blocked by each other.
The saved layout and the M28U serial descriptor agreed across reconnects.

[Dell's UD22 port map](https://www.dell.com/support/kbdoc/en-ie/000202555/only-two-monitors-display-on-dell-universal-dock-ud22)
identifies the DisplayPort next to Ethernet as dependent on DisplayLink.
HDMI and the DisplayPort next to HDMI or the USB-C output can operate without
the DisplayLink driver. Confirm the dock model and physical socket before
applying this map. A driver connector index is not a physical port label.

## Implemented in Rust

`dockcap::displaylink` forbids unsafe Rust; its artifact parsers borrow input slices. Its USB adapter uses
`nusb`'s native macOS IOKit backend; there is no libusb dependency or vendor helper
process. System framework calls still use the operating system's native ABI.

### ELLA/SPKG container

Observed header validation starts at ARM64 VA `0x1001fc958`, and the TLV walker at
`0x1001fcda0`:

| Offset | Representation | Meaning |
| --- | --- | --- |
| 0 | 4 bytes | literal `ELLA` |
| 4 | little-endian u32 | complete container length |
| 8 | little-endian u16 | TLV range offset |
| 10 | little-endian u16 | TLV range length |
| TLV + 0 | little-endian u16 | tag ID |
| TLV + 2 | little-endian u16 | value length |
| TLV + 4 | bytes | value, then padding to an even boundary |

The whole container must have a length divisible by four. This build permits up
to `0x200000` bytes normally, or `0x6400000` with the eight-byte `0x5346` tag
(`SF`, described in diagnostics as fragmented SPKG). Fragment reconstruction
is not implemented. Known size checks cover `0x4452` (8), `0x4556` (3),
`0x4c52` (1), and `0x5346` (8). Unknown tags, duplicates, raw values and order
are preserved. Text decoding does not replace malformed bytes.

### Metadata queries

The call at `0x1001fbfe8` supplies `0xc1`, request, value 0, index 1, a buffer
and response length, and timeout argument `0x1388`. USB setup-field interpretation
was initially inferred from this call and then exercised on the connected dock.
The four little-endian u64 lengths reside at VA `0x100460178`
(universal-container file offset `0xba0178`).

| Request | Driver diagnostic | Expected bytes |
| --- | --- | ---: |
| `fb` | `DfuGetVmmDeviceCustomerAndBoardId` | 4 |
| `fc` | `DfuGetVmmDeviceType` | 3 |
| `fd` | `DfuGetVmmDeviceFirmwareVersion` | 6 |
| `fe` | `DfuGetFirmwareDescriptor` | 16 |

The adapter requires DisplayLink VID `17e9`, an enumerated DFU interface 1,
then checks that interface's active descriptor after a normal claim. It never
detaches a driver, resets the device, changes configurations, downloads firmware,
or sends bulk OUT data. Claims are owned by the connection and released on drop.
Short responses remain errors carrying their original bytes.

Live observations on the connected `17e9:6013` Dell Universal Hybrid Video Dock:

| Request | Actual result |
| --- | --- |
| `fe` | `10 40 0c 03 25 0a 0c 6d 52 69 64 67 65 44 6f 63` |
| `fb` | `04 40 00 00` |
| `fc` | successful transfer with **zero** response bytes; length error |
| `fd` | successful transfer with **zero** response bytes; length error |

`fe` contains the literal `RidgeDoc` at response offset 8, matching a bundled ID.
The Rust descriptor parser enforces exactly 16 bytes, prefix `10 40`, and eight
ID bytes each equal to NUL or printable ASCII, matching decoder `0x1001f7b04`.
It exposes bytes 2..4 as raw version bytes, bytes 8..15 as the exact ID, and
retains all remaining bytes. These results validate
metadata access only. They do not validate display initialization or frame output.
The vendor's VMM-specific caller checks for response `03 40 01` before continuing
to version/board reads (`0x1001fa644`); query availability is device-dependent.

### Transport discovery reads and endpoint inventory

The `family` query reproduces `C0/06`, value/index zero, four bytes and a
5500 ms timeout (`0x100285134`, wrapper `0x10027bc0c`). On the connected Dell
it returned endpoint STALL. Its associated initialization path is therefore
not established as applicable to this dock.

`descriptor22` reproduces `C1/22`, value 1, interface 0, 28 bytes and a
1000 ms timeout (`0x100230284`). The live response was 28 zero bytes.
Consumer `0x10023033c` requires flags bits 1 and 2 before using an optional
network address. It treats offset 4 as a little-endian u32 and formats its
highest octet first, with a little-endian u16 port at offset 24. When both
prerequisite flags are present but address/port is absent, bit 8 causes a
500 ms retry. Rust preserves the complete descriptor and exposes these gates;
it performs no automatic polling. Zero flags provide no network endpoint.
This descriptor does not establish USB video readiness.

Cached descriptors on this device show configuration 1 active, with:

| Interface / alternate | Class/subclass/protocol | Endpoint addresses |
| --- | --- | --- |
| 0 / 0 | `ff/00/03` | `02`, `84`, `08`, `0a`, `0b`, `0c` (all bulk, max packet 1024) |
| 0 / 1 | `ff/00/04` | `08` (bulk, max packet 1024) |
| 1 / 0 | `fe/01/01` | none |

Other advertised interfaces provide audio and network classes. The inventory
retains every configuration, alternate, endpoint attribute, raw maximum packet
size and interval. It does not determine the current active alternate or assign
video/command roles to endpoints. Device-control queries use endpoint zero
without an interface claim; inventory does not select an alternate setting.

### Live plaintext and authenticated control session

A second source now corroborates and extends the native findings: Mike Lothian's
[Vino v3 protocol submission](https://lore-kernel.gnuweeb.org/dri-devel/20260826163913.7052-1-mike%40fireburn.co.uk/),
pinned to [commit 3dfa2df6107cd046d9732d352e1b15fbd77f14ab](https://github.com/FireBurn/linux/tree/3dfa2df6107cd046d9732d352e1b15fbd77f14ab/drivers/gpu/drm/vino).
Its Linux implementation is a research reference, not a dependency. The Rust
code here implements the protocol facts using native `nusb` and RustCrypto.

`link::ControlLink::open_ridge` requires the literal `RidgeDoc` identity,
configuration 1 already active, and interface 0 alternate 0 advertising
`ff/00/03`. It normally claims that interface and opens bulk `02/84`; it does
not detach another owner, select another configuration, flash firmware or reset
the USB device. Ridge's transient `40/24 value=3` transition and `C1/22` read
precede three plaintext EP02 transfers (16, 32 and 80 bytes), interleaved with
standard descriptor reads. USB messages ending at an exact maximum-packet-size
boundary receive a terminating zero-length packet.

The live dock accepted `40/24`, all three transfers, and returned **39 bytes** on
EP84: `000023000400000025000000000000001500900000000000000000000000000000000000000000`.
This response is transport evidence, not a display-ready indication.

`wire::Envelope` interprets EP02/EP84 control headers as 16 bytes: LE16 stored
length at 2 excludes four physical bytes; LE32 type at 4, LE16 identifier at 8,
LE16 auxiliary at 10, and LE32 sequence at 12. It supports concatenated envelopes
and rejects truncated/oversized boundaries. The auxiliary word is explicit and
must not be interpreted as the packet logger's header extension byte.
The first startup records independently match the recovered RESET and TRANS
constructors. The probe record comes from the public protocol evidence.

`session::authenticate` uses fresh OS randomness, RSA-OAEP-SHA256 under the peer's
certificate public key, AES-derived keys, and HMAC-SHA256. On this Mac it verified
**H prime, L prime and V prime** against the dock and completed the repeater path,
leaving inner counter 9. This proves the peer holds the exchanged key; a trusted
certificate-authority chain has not been implemented. Owned secret key arrays
use `Zeroizing`, secret state has no `Debug`, and diagnostics do not print keys.

The Rust client then sent the plaintext control arm and an AES-CTR/AES-CMAC hello.
It verified the reply's CMAC and echoed counter 9. This firmware's reply begins
with words `004c 0000 0009`, differing from the request's `0014 0000 0009`.
The reply's first word is retained rather than assumed to equal the request.
The resulting next counters are inner **10**, cipher block **2**. Control MAC
verification uses the observed direction/head nonce variants and rejects modified
ciphertext, tags and sequence counters.

These are real hardware exchanges using only this Rust implementation and OS USB
APIs. Monitor discovery, decoder setup, mode programming and video transmission
have since gained live verification on the connected Dell dock. Later sections
record user-confirmed patterns and captured desktop output.

### Partial DL3 packet layout

Packet constructors, transport length consumers, and the logger at `0x1002150b8`
establish these fields. Kind-name references reside at `0x10053ec88`:

| Offset | Observed extraction |
| --- | --- |
| 2 | little-endian u16 physical packet length **minus four** |
| 4, low nibble | 0 NOP, 1 RESET, 2 TRANS, 3 MAP, 4 DATA; others preserved |
| 5 | raw flags |
| 6 | little-endian u16, low ten bits printed as `b` / `off` |
| 6, bits 12..14 | fragment value, used only when flag `0x40` is set |
| 8 | byte printed as `ss`; full semantics unresolved |
| 11 | extra header length |
| 16 + extra header length | payload start |

The physical base header is **16 bytes**, although the stored length counts only
12 of those bytes. The independent consumer at `0x10022eab0` adds four before
sending; the buffer walker at `0x100214884` rounds `(stored length + 4)` up to a
four-byte stride. Initial NOP and RESET constructors allocate 16 bytes and write
stored length 12; MAP allocates 144 and writes 140. These producer observations
correct the misleading 12-byte-header inference obtainable from the logger alone.

The parser accepts one explicitly delimited packet. It checks its length and
extension bounds and preserves all unknown bytes/bits. It does **not** identify
a packet in arbitrary traffic, validate sync/checksums, decode atoms, reassemble
fragments, or synthesize a valid session. Rust can reproduce the NOP/RESET/MAP constructors
before their transport finalization; the MAP bitmap still needs population.
The TRANS constructor (`0x100226894`) writes 32 physical bytes, stored length 28,
combines a checked 5-bit/3-bit selector at byte 8, stores an opaque byte at 16,
a little-endian flag word at 18, and a **big-endian** counter at 24. The Rust
constructor preserves this mixed endianness.

`apply_transport_counter` reproduces the terminal sender header writes: zero
the first u16, preserve flag bits 3..7, and replace bits 0..2 with the current
counter. Counter advancement remains the caller's responsibility; the source
can skip incrementing on some paths (`0x10022d598`, increment at `0x10022ea54`).
Constructor goldens establish exact initialized bytes. Synthetic tests prove parser
behavior, not compatibility with a recorded DL3 stream.

### USB stream routing

`routing::UsbRouting` ports three explicit strategies. All accept only logical
receive stream 5 and map it to endpoint `84` (`0x100213c94`, `0x100213f90`,
`0x100214084`). Unsupported streams return an error.

| Strategy | Logical OUT stream → USB endpoint |
| --- | --- |
| `SingleOut` (`0x100213cfc`) | 0, 1, 4, 5 → `02` |
| `SeparateOut` (`0x100213ff8`) | 0 → `08`; 1 → `0b`; 4, 5 → `02`; 10 → `0a`; 11 → `0c` |
| `IndexedOut` (`0x1002140ec`) | 0, 16 → `08`; 4, 5 → `02`; 8, 24 → `0a` |

The table strategy is gated by mask `0x0c33` and table `0x10046020b`.
Its factory `0x10016ca30` supplies the endpoints `08 0a 0b 0c` separately.
The sibling factory `0x10016dba0` selects the indexed strategy. Selection depends
on a higher-level device classification that remains unresolved; no profile is
chosen automatically from matching descriptors. Stream names and video/control
roles are not inferred from the numbers.

The native predicate `0x1002a28f0` requires VID `17e9`, configuration 1,
`ff/00/03` and a nonempty descriptor vector. It does not explicitly require
interface number zero. Endpoint arguments are USB addresses, not IOKit pipe
references: the native adapter builds that separate mapping from pipe properties.
These facts narrow transport reconstruction but do not establish a startup recipe.

### Raw 16-bit memory writes

`raw16::encode` ports the scalar command layout recovered at `0x100296114`:
`AF 68 address24BE count8 pixels16BE...`. It emits up to 256 pixels per command;
a count byte of zero means 256. Addresses advance by two bytes per pixel.
The encoder validates the 24-bit address range and sizes the complete expanded
output before allocation. Callers supply u16 pixel words; channel layout is
not inferred from the bytes.

The compressed encoder at `0x10026285c` also falls back to this command. Its
connection to DL3 atom wrapping and to the connected dock remains unresolved.
This is a recovered memory-write primitive, not yet a working display encoder.

### Downstream setup and offline colour transform

`ControlSession` now owns its USB connection, traffic keys and both counters.
An incomplete OUT or failed reply decode poisons the session. Counters advance
only after a complete OUT. The16-bit echoed request ID wraps independently;
preflight rejects32-bit cipher counter wrap and invalid message recipes.
Ridge downstream setup delivers fresh per-head keys, finalizes only channels
that returned Rrx, commits the engine and refreshes interface state. H′/L′
responses are verified when present; Ridge's drain-only path does not require
these optional per-head responses. This differs from the mandatory dock-wide
H′/L′/V′ authentication already tested on hardware.

Plaintext outer `25` messages are accepted only for downstream HDCP subtype
`84`; their plaintext provenance is preserved. They cannot establish an
integrity-verified control acknowledgment, EDID, presence or readiness.

EDID discovery runs sequentially because Ridge shares one handler between its
connectors. Two acknowledged engage requests carry the connector at offsets
22 and 23. After engagement, discovery clears previous presence, readiness and
EDID state. Only the newest probe's CMAC-verified counter echo may establish
presence and read completion; pre-engage descriptors and older probe replies
are discarded. Silence remains unknown. Base/extension lengths and every block
checksum are validated, and the synthetic bridge descriptor is rejected.

This gate is tested offline. EDID pushes have no established connector tag, so
serialized selection and a fresh probe still require hardware validation against
late untagged replies. Runtime bracket recovery is not implemented yet.

`haar::analyze_bgra_block` independently implements the 8-bit reversible colour
conversion and three-level Haar transform in pure Rust, including the fine-band
Morton ordering. `haar::encode_strip` adds signed quantization, the Ridge/Wide
significance tree, differential DC and two AC row streams. Tests cover primary
colours, alternating axes, an impulse, negative ties and escape ceilings. An
independent test bit-reader decodes an x+y gradient and compares every DC/AC
coefficient against analytical values. The published DL-3x00 flat-strip fixture
uses the Narrow dialect and is not treated as a Ridge capture golden.

`video::BgraSurface` validates caller-selected geometry, stride and byte coverage
without copying input. `video::encode_frame` streams strips into raster-order
records, respecting the 4080-byte stride cap, 16-byte alignment, padding count,
band parity and opening/running record flag. It appends the three presentation
records and enforces a caller-selected output budget. Tests parse complete flat
and high-detail frames to check coverage, splitting and edge padding.

`video::decoder_configuration` generates five Wide decoder tables from their
category boundaries, followed by the quantization parameters. Table boundary
words match the pinned publication. `video::encode_opening` combines ten arm
records and an opening frame into one contiguous buffer; sealed records use
block counters 0, 1, 2 and 71, covering disjoint ranges through block139. Control
and video configuration share one CTR/CMAC implementation. The complete arm
prefix and first pixels share the initial USB transfer; larger frames continue
through full64KiB intermediate transfers. This corrects the earlier overly
strict description that the entire frame had to occupy one USB transfer. The
low-level offline builder does not own a live stream's counter lifecycle.

`edid::Edid` owns signature, length, extension coverage and checksum validation;
monitor discovery reuses it rather than checking the same bytes independently.
It retains supplied bytes and reports base/CTA detailed timings with source
offsets and preference. Invalid timing flags and unsupported extension formats
remain explicit issues alongside valid modes. Standard/established timings,
CTA short video descriptors and DisplayID timing expansion remain unsupported.
EDID field definitions were checked against the primary Linux
[EDID structures](https://raw.githubusercontent.com/torvalds/linux/master/include/drm/drm_edid.h)
and [detailed timing decoder](https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/drm_edid.c).
Only layout facts were used; no parser bodies were copied.

`mode::Timing` validates progressive SDR geometry and preserves exact clock and
sync polarity. It builds Ridge48/22 payloads with the fixed4000/6000 allocation,
full32-bit clock field, matched CTA identifiers and fresh caller-provided token.
The Ridge clock ceiling is publication-derived. An unmatched timing receives no
guessed CTA VIC, and a structurally valid mode is not proof the dock can carry it.

`ControlSession::start_video` requires a timing found in that connector's retained,
validated EDID and a downstream traffic key. It pre-encodes the initial frames,
sends the Ridge sink bracket and timing, then sends the arm/pixels and a continuous400ms carrier tail. `present_frame` owns the logical frame counter and training flag,
validates dimensions and polls control status. Full surfaces are presented
eight times during the first3seconds and twice afterward, following the pinned
Ridge policy. The encoded pixel payload is reused; the codec restates its frame
trailer for each presentation. The owner's run loop maintains250ms status polling
even when ScreenCaptureKit delivers no changed pixels. Successful USB completions mean
submission, not observed scanout. Live runs now reached Ridge mode activation,
arm/video transfers and captured desktop submissions on connector 1 of the Dell
17e9:6013. A 15-second run completed 29 capture-frame submissions without a sink
error. The user confirmed visible direct-colour output at1440p60. Captured desktop
runs initially produced flicker followed by black/no signal. Adding the recurring
session heartbeat subsequently produced user-confirmed patterns and desktop
output. Sustained performance remains under investigation.

Video queues use the claimed interface's08/0b endpoints with at most eight64KiB
transfers pending. No control-style ZLP is inserted between video chunks. Error
paths cancel and drain within a cleanup deadline, retain unreaped transfers in
the owned endpoint, and poison the session. Cleanup can be retried without
reviving the stream. Queue tests cover full/short completions, timeout, mixed
cancellation outcomes and retained ownership; simulated completions do not
establish native macOS behavior.

The [18.0.13 ARM64 analysis](codec-rea-18.md) found compact code-length
counts that expand to all five Wide decoder tables. The full expanded
tables and the two Rust quantizer blocks have no literal matches in that
image. The native quantizer producer and the negotiated choice on this
dock remain unresolved.

An earlier monitor run stopped at exclusive claim (`0xe00002c5`) while Manager
was running. After the user closed Manager and authorized the live test, Rust
claimed the interface and verified dock-wide and both downstream H′/L′ proofs.
Connector 1 supplied a checksum-valid 384-byte physical descriptor. An initial
absent status can describe the unengaged handler left by the prior owner, so the
bounded kick/engage exchange now runs before discovery is declared unsuccessful.
The post-engage authenticated presence/readiness gate remains required.

Protocol facts were cross-checked against
[Vino v3 at pinned commit 3dfa2df](https://github.com/FireBurn/linux/tree/3dfa2df6107cd046d9732d352e1b15fbd77f14ab/drivers/gpu/drm/vino).
Its GPL research source remains outside this MIT repository; no driver source
bodies or Linux dependencies were imported.

### Capture sink and independent desktop source

`displaylink::sink::CaptureSink` binds exactly one capture display ID, BGRA
format and monitor mode to the owned USB session. The first valid callback starts
the mode and later callbacks submit frames. Invalid identity, layout, dimensions
or byte coverage never start USB I/O. A retained handle exposes submission state,
shutdown errors and cleanup retries; failures retain the typed session error and
stop further writes. Tests use simulated output to verify this lifecycle.

`stop_video` presents black for the publication's120ms interval, closes the
stream bracket, powers down the Ridge sink and retires/zeroizes that head's key.
It leaves other heads' keys owned by their channels. Live shutdown verification is recorded with each test log; no physical
blanking effect is inferred from control acknowledgments. Solid surfaces avoid allocating an uncompressed black
framebuffer solely for shutdown encoding.

`virtual_display::VirtualDisplay` provides a Rust owner for an independent
CoreGraphics virtual desktop, separate from the USB transport. Its private class
and selector facts were checked against
[Chromium's macOS virtual-display implementation](https://chromium.googlesource.com/chromium/src/+/HEAD/ui/display/mac/test/virtual_display_util_mac.mm).
All required selector ABIs are checked before creation. The owner is confined to
the main thread, retains the display and dispatch queue, and uses the object's
ARC lifetime as removal authority. No vendor process or Objective-C source file
is required. Runtime creation and ScreenCaptureKit capture now have live proof.
macOS initially selected a 1920×1080 mirror group; an app-scoped transaction now
places the owned source beside the existing desktop and detaches mirrors involving
that source. The physical EDID mode is 3840×2160 at 60 Hz; ScreenCaptureKit scales
the virtual desktop to that transport size, and the sink validates every buffer.
The creator process can report no current CGDisplayMode even while a fresh
process observes the live desktop. Requested geometry is never substituted as
observed mode metadata. The creator's cached CoreGraphics inventory can retain a removed ID. A fresh
process confirmed immediate disappearance after release, and shutdown now checks
a successful fresh ScreenCaptureKit inventory instead. Query errors remain errors;
absence is never inferred from a timeout. The final live run returned0 and a
separate process verified the laptop display alone.

The project now lives under REA's ignored `_reference/dock-capture-rs` directory
as its own Git repository. The original path remains a compatibility symlink.
Evidence is available through `_reference/displaylink-protocol-analysis`, linked
to its original Downloads location. Relocation verified55 source-file hashes
and identical nested Git status; REA's tracked worktree remains unchanged.

### Standalone command orchestration

`dockcap displaylink drive REGISTRY_ID CONNECTOR` now connects the complete code
path: read-only ABI/Screen Recording preflights, exact-registry USB open,
authentication, owned EDID discovery and detailed-mode selection, independent
virtual desktop, source-bound capture, queued video and shutdown. It never quits
or uninstalls DisplayLink Manager. An exclusive-open failure occurs before virtual
display creation. This command now has live authentication, monitor discovery,
virtual desktop capture and USB-video submission evidence. Direct colour and
captured desktop output have user confirmation with Manager closed. Reliable cold
startup, automatic reconnect and usable sustained frame rates remain unfinished.

Defaults are30seconds and30fps; `--seconds 0` runs until Enter. Optional
`--mode-offset` selects an exact base/CTA detailed timing in decimal or hex;
otherwise the first supported preferred DTD is used, followed by other advertised
DTDs. No synthetic timing is supplied. Requested rates above the chosen monitor's
rounded refresh are rejected. `--budget-mib` selects the encoded output budget.
Submitted-frame counters report completed USB submissions, not physical output.

`CaptureSession::start_owned` returns an owned stream after a timed-out or failed
asynchronous start, while early failures return no stream. The standalone command
holds the virtual source during stop retries. If capture stop or cancellation
cleanup remains unconfirmed after bounded retries, it terminates with resource
owners still on the stack rather than removing the source beneath a possibly
running stream. Normal shutdown checks that the virtual ID disappears after its
owner is released. The legacy `CaptureSession::start` adapter keeps its previous
best-effort-discard behavior and is not used by this standalone path. Native
late-start behavior remains unverified. Live capture stop and removal evidence
is retained in the external test logs; a removal timeout is reported as a failure,
not hidden as a successful shutdown.

The supplied Manager17.0.24 `" SetMode "` literal at thin-file offset`0x4a4f02`
has an xref in procedure`0x1000e195c`'s surrounding change-notification formatter
(the reference instruction is`0x1000e1a7c`). Its bit tests produce BeginConf,
Moved, SetMain, SetMode and Add/Remove labels: this is **not** the USB48/22 builder.
The `NM24` literal at`0x460f48` has no xrefs reported by the current analysis.
These leads do not establish native mode-field serialization. Full new Evidence
records and pseudocode were retained in the external analysis folder.

### Release performance and control timing audit

The offline `dockcap-lab` / `encode_bench` binary measures complete encoded frames, including
record framing and trailers. A64-bit entropy accumulator replaces per-bit output
writes. A comparison harness found256 structured/seeded-noise strips byte-identical
to the preserved pre-optimization Rust implementation. This establishes refactor
equivalence, not correspondence with a captured Ridge frame.

Sequential release processes measured one first encode and10 warm samples each.
Warm median times on this Mac:

| Frame / deterministic pattern | Before | After |
| --- | ---: | ---: |
|1920×1080 black |15.0ms |15.4ms |
|1920×1080 desktop |35.0ms |19.3ms |
|1920×1080 noise |138.2ms |30.5ms |
|2560×1440 desktop |60.3ms |33.5ms |
|2560×1440 noise |246.5ms |53.8ms |

These are single-encode costs, excluding capture, USB and the mandatory repeated
presentations. They do not establish end-to-end FPS. Whole-process user CPU for
11 noise encodes at1080p fell from1.54s to0.34s. Peak RSS stayed around92MB there;
the1440p noise case increased from130.5MB to153.3MB. No memory improvement is
claimed. First-encode timings, p95, elapsed/user/system CPU and peak RSS for every
case are retained in the local `encoder-performance-report.json` and `.time`
logs. Each benchmark had one process and no child workers. The first sample is
not a cold OS-cache measurement. Background/thermal and agent/provider costs
were not measured. Release compilation was measured separately at6.15s elapsed.

Interactive mode/status/marker requests now wait for their authenticated echoed
counter and return immediately on it, rather than adding a10ms quiet read after
every request. The64ms/1MiB reply budget allows asynchronous bursts without
assuming setup's24-read drain cap. Plaintext echoes never satisfy this wait;
envelopes after the matching reply remain queued. Missing replies poison the
session instead of being reported as mode success. Setup keeps its Ridge drain
behavior. This is a protocol-derived timing correction with offline batch/MAC
tests; actual dock acknowledgment latency and activation cadence remain unverified.

## Commands

```text
cargo run -p dockcap-cli -- displaylink drive --help
cargo run -p dockcap-cli -- virtual-api
cargo run -p dockcap-cli -- displaylink firmware /absolute/path/image.spkg
cargo run -p dockcap-cli -- displaylink packet /absolute/path/one-packet.bin
cargo run -p dockcap-cli -- displaylink edid /absolute/path/monitor-edid.bin
cargo run -p dockcap-cli -- displaylink queries
cargo run -p dockcap-cli -- displaylink usb
cargo run -p dockcap-cli -- displaylink query REGISTRY_ID fe
cargo run -p dockcap-cli -- displaylink handshake REGISTRY_ID
cargo run -p dockcap-cli -- displaylink authenticate REGISTRY_ID
cargo run -p dockcap-cli -- displaylink control REGISTRY_ID
cargo run -p dockcap-cli -- displaylink monitors REGISTRY_ID
```

`queries` is offline. `usb` enumerates without claiming interfaces. `query` sends
one vendor IN request to the exact current registry ID shown by `usb`; IDs change
on reconnect. Valid requests are `fb`, `fc`, `fd`, `fe`, `family`, `descriptor22`. They are not interpreted
as general-purpose device startup commands.

## Remaining reconstruction

- Expand downstream authentication and monitor discovery beyond the tested dock.
- Improve first-attempt cold startup and measure sustained video performance.
- DL3 reset/acknowledgment, map, atom and transaction semantics and sequencing.
- Complete mode discovery beyond base/CTA detailed timings and verify status ownership.
- Broaden source-bound FrameSink and blank/shutdown validation beyond this Mac.
- Automatic hotplug/recovery and native-resolution virtual-display selection.

Verification performed: the Rust CLI parsed all four supplied firmware images;
unit tests cover malformed boundaries, source constructor bytes, mixed
endianness, count-256 encoding, and descriptor byte validation. USB metadata, plaintext startup, authentication and encrypted hello exchanges
above are real hardware observations. The source-bound frame sink now transmits
to the dock and the user confirmed rendering and movement on the physical TV.
This is experimental hardware-specific proof, with the reliability and performance
limits listed above.

### Live visual diagnosis

The Gigabyte4K gaming display supplied three-block EDID on connector1. Its parsed
detailed timings include4K60 at offset0x36,1440p60 at0xaf,1440p120 at0xc1 and
1080p144 at0xd3. The DisplayID extension remains unsupported; no1080p60 fallback
was invented. `displaylink pattern` bypasses virtual desktop/capture and sends
solid colours; `detail-pattern` cycles red, a generated gradient and an8-pixel
checkerboard. Both reuse the same authenticated connection and advertised timing
selection as `drive`, support Enter for graceful stop and use a finite default
duration. Tests are bounded and do not flash or update firmware.

The user saw colours during the direct1440p60 test, but desktop runs lost signal.
Short detailed-pattern tests were inconclusive about the transition because their
shutdown also blanks the screen. Longer held tests subsequently isolated the
missing recurring heartbeat; see the successful validation below.
The temporary omission of the steady-state record bit was restored without
claiming a fix. USB completion counters establish submission, not usable desktop
scanout. See the live-hardware findings and original logs in the evidence folder.

### Independent session heartbeat

The pinned reference control worker sends `16/75` every three seconds in addition
to runtime `14/0c` status queries. Rust previously sent that heartbeat only once
during setup. `ControlSession` now owns the recurring heartbeat deadline, and
its maintenance path services it independently of per-head video training and
status clocks. Bounded EDID polling also services it and passes any interleaved
replies back to the discovery owner. The32-byte inner message carries `e0 2e` at
offsets22–23 and zero tail bytes. A counter-matched, CMAC-verified reply is required
before the next deadline is scheduled. Live logs confirm recurring acknowledgments;
physical detail and desktop validation subsequently passed. No temporary
training-duration or image-record-bit override remains in the source.

### User-confirmed extended desktop

After adding recurring session heartbeats, the user confirmed visible red,
gradient and checkerboard output at1440p60. That test ran its full180seconds
and shut down normally. The next `drive` test programmed the monitor's advertised
3840×2160p60 timing and delivered121capturedframes with zero sink errors, unreadable
frames or callback panics. The user confirmed the macOS desktop and pointer/window
movement worked on the Gigabyte display with DisplayLink Manager closed. Capture
stop, dock shutdown and virtual-source removal completed successfully (exit0).

This proves working extended-desktop output on the connected hardware. The
virtual canvas observed by a separate process was1920×1080; ScreenCaptureKit
scaled it to the4Ktransport. Capture was capped at10fps, so this is not a claim of
native4Kdesktop rendering or60fpscapture. No vendor uninstallation has
been performed. The exact physical observations and log digests are retained in
`rust-working-desktop-findings.json` under the external evidence directory.

### Cold reconnect and measured performance

The user physically disconnected USB and removed dock power for ten seconds,
then reconnected both. The dock re-enumerated with a new registry ID. The first
Rust attempt failed after a mode acknowledgment; its original error was masked
by cleanup, so the underlying cause is unknown. Error reporting now preserves
both the primary failure and shutdown failure. The pinned Ridge reference also
performs1300ms of status polling between discovery and mode programming; that
readiness interval is now implemented, including recurring heartbeat service.
A subsequent Rust run produced a user-confirmed desktop without reopening
Manager. This establishes recovery after a power cycle, but does not establish
reliable first-attempt cold startup: the failed attempt had already touched the
device. There is no automatic detection/reconnect service yet.

Drive now discovers EDID only for the explicitly selected connector while still
authenticating/finalizing both shared downstream channels. This avoids spending
the empty connector's discovery deadline during startup. Selection validation
rejects empty, duplicate and unsupported connector indices before I/O. The
subsequent4K run reached its first completed desktop frame in7.280seconds.
The relevant gates passed:114library,15scenario and2CLI tests; release build and
workspace all-target Clippy with warnings denied. Two live capture tests were
ignored; physical acceptance comes from the user's observations above.

Raising capture's cap from10 to30fps did not produce30fps output. The user still
reported sluggish movement. In an offline release benchmark with20warm samples,
the4K desktop-pattern encoder took79.735ms median (82.060ms p95), or12.54fps
before USB. The1440p equivalent took34.715ms median (36.597ms p95), or28.81fps.
Their separate process measurements were1.90s wall/1.66s user/0.02s system,
171589632bytes maximum RSS for4K; see the benchmark JSON and time files for
complete measurements. The live driver remained open in the background, so
these are not isolated-machine measurements; agent tokens and process-family
memory were not measured. Live4K logs reached9.1completed updates/s, while
the subsequent1440p run reached18.6. Content and movement differed, so this is
not a controlled end-to-end comparison or a sustained-rate claim.

The user also reported temporary disturbance of the MacBook screen on disconnect.
The driver currently terminates a failed output session and releases its virtual
source. macOS topology changes are a possible explanation, not an established
diagnosis. Seamless reconnect and preservation of the laptop's presentation
still require a dedicated live regression.

### Exact-pixel encoder reuse

The active video owner now retains a byte-bounded `FrameEncoder`. Each64×16tile
is compared against the exact BGRA samples used for its previous encoding,
including edge padding generated by the surface owner. Matching tiles reuse
their encoded strips. Changed tiles are encoded again. Geometry changes discard
the cache, and insufficient cache budget falls back to ordinary encoding.
This memoizes computation only: every output still contains every strip in the
same raster order and uses the existing full-frame presentation policy. It does
not depend on capture dirty rectangles, content-coordinate scaling, or assumptions
about which hardware buffer was last updated. Cached samples are pixel data held
only for the lifetime of the active video session; they are never written to disk.

A regression compares cached output byte-for-byte with the ordinary encoder
through pixel changes, padded rows, edge tiles, geometry changes, opening/running
flags, connector and frame-counter changes, output-budget failure/retry, and
insufficient cache budgets. The new gate passed115library,15scenario and2CLI
tests, release builds and all-target Clippy. Two live capture tests remain ignored.

For equivalent4K desktop-pattern samples with a64-pixel-wide changing stripe,
40warm encodes measured78.897ms median/93.198ms p95 without reuse and10.840ms
median/13.035ms p95 with reuse. Both emitted5676848bytes on the last sample.
Whole benchmark process measurements changed from3.43s wall,3.28s user,0.03s
system and105906176bytes maximum RSS to0.55s wall,0.51s user,0.02s system and
156844032bytes maximum RSS. These are synthetic partial-change workloads;
full-scene changes get less reuse, and neither encode-only rate proves delivered
FPS. First encodes were135.754ms uncached and82.946ms cached; those single cold
samples are uncontrolled and do not establish a cold-start improvement. Allocator
and process overhead are outside the cache's payload/metadata budget. Process-family
memory and agent tokens were not measured. The ordinary live driver was open in
the background; build processes had completed before this comparison.

### Native-resolution correction and remaining motion limit

The user confirmed the optimized1440p run was smoother but still sluggish and
described the picture as blurry. A fresh inventory showed a native2560×1440
source in that run. Returning to a4K physical timing still selected a1920×1080
virtual mode, despite requesting3840×2160 and offering that mode at construction.
The creator process could not retrieve its mode inventory; a fresh Rust process
could, and listed the requested3840×2160 mode alongside lower resolutions.

A direct `CGDisplaySetDisplayMode` experiment unexpectedly restored mirroring
and made the virtual output main. That path was stopped; releasing the virtual
source restored the built-in panel to3024×1964 pixels,1512×982points,120Hz, main
and unmirrored. This exposed the need to own mode and topology together.

The implemented correction selects an OS-offered mode and stages it with the
existing displays' mirror relationships and origins in one CoreGraphics
configuration. Only the owned virtual source changes mode; it and any mirror
targeting it are detached. `ForSession` avoids saving permanent preferences and
keeps the result after the short helper exits. The parent retains the virtual
source throughout. The helper verifies the explicit ID, serial, vendor0x0d0c,
product1, active state and non-built-in status before configuration. Those checks
establish identity; the parent's retained object establishes ownership. Unknown
mode inventory, missing native mode or mismatched identity fail visibly.

Normal `drive` startup now launches the same Rust CLI executable's internal
`displaylink _owned-source-mode` adapter before capture. A five-second deadline
is serviced while pumping display events. The parent owns the child handle,
kills/reaps it on unfinished paths and retains source ownership through that
cleanup. No vendor binary/helper is involved. The superseded creator-cache mode
attempt and separate experiment source were removed; the platform module owns
the single mode-selection implementation. Current objc2 binding documentation
was fetched through Context7 and checked against installed0.3.2 declarations.

Fresh queries after the atomic transaction showed a3840×2160p60 virtual desktop
beside the unchanged built-in panel. The user confirmed: sharper, small icons,
HD-looking, no blur; movement still a little sluggish. Small icons reflect the
current1×native4K workspace, not a HiDPI scaling implementation. The manual
native-mode run completed817frames with zero sink errors, unreadable frames or
callback panics. Shutdown acknowledged, fresh capture inventory excluded the
source, and a separate process confirmed only the original built-in display.

The automatic native-mode build passed132tests, release build and all-target
Clippy;2live capture tests remain ignored. Live startup independently confirmed
native4K on virtual source64 and unchanged laptop state. This run raises capture's
cap to60fps on the advertised4K60 timing. The user confirmed sharp output but still sluggish movement.
It does not establish60fps delivery or120Hz output. Automatic reconnect and the
user-reported temporary laptop disturbance on physical disconnect remain open.


### HiDPI feature scope and measured transfer limit

The vendor support article describes Additional HiDPI modes as3008×1692 and
2560×1440 scaled modes on Apple Silicon, enabled by default since Manager15.0:
https://support.displaylink.com/knowledgebase/articles/1993915-displaylink-manager-app-experimental-hidpi-modes
The supplied image contains the exact preference key `EnableLargeHiDPIModes`
and a UI description for scaled3008×,2560× and more modes. The current focused
artifact trace establishes a preference read/write path, not a changed codec,
wire protocol or high-refresh capability. Its native producer remains under
analysis. No vendor HiDPI implementation is claimed for Rust yet.

The driver now reports encoder and USB-transfer durations separately for completed
updates, along with actual wire bytes including repeated presentations. Live
steady samples on the native4K desktop measured about7–8ms encoding plus28–29ms
USB transfer for approximately2.34MB across both full-surface presentations.
The60fps cap therefore did not establish60fps delivery; prior sustained movement
intervals were around26fps. These are observations for that content, not a
controlled maximum-throughput benchmark. Source65 remained3840×2160 beside the
unchanged built-in panel in fresh enumeration. The helper also rejected a
built-in target and a wrong serial in live negative checks without changing
either display. Release build, all-target Clippy and focused DisplayLink tests
passed after adding timings.

The pinned Ridge reference separates full keyframes (two presentations) from
ordinary damage updates (one presentation), retaining changed strips for three
logical submissions. Rust currently sends full surfaces on every update.
Implementing a correctly committed buffer/damage ledger is a concrete next
performance step; simply raising capture's cap or adding HiDPI modes does not
remove the measured transfer time. Partial-region output remains unimplemented.

### Native HiDPI workspace selection

The user selected a2560×1440 logical workspace for the4K TV, with the1080p Acer
to follow after scaling is accepted. `drive --hidpi-width 2560` now keeps three
sizes separate: logical workspace2560×1440, Retina backing5120×2880, and physical
transport3840×2160. Source geometry preserves the selected output aspect ratio
using integer arithmetic, rejects fractional point heights and overflow, and
bounds the backing's uncompressed BGRA footprint to128MiB. The capture buffer
and USB sink retain the physical timing's dimensions. Source serial identity
includes backing geometry and the HiDPI selection.

The first experiment supplied a single half-size private mode with HiDPI enabled.
macOS exposed ordinary1×modes; strict pixels-and-points matching rejected it before
capture/video startup. The virtual source disappeared and the built-in display
returned to its original state. A second bounded diagnostic retained actual
offered dimensions rather than labeling the requested size as observed.

The corrected producer advertises pixel-sized primary and secondary modes with
HiDPI enabled; both share the requested aspect ratio and fit the descriptor's
maximum. The fresh mode owner requests alternate scaling variants through
`kCGDisplayShowDuplicateLowResolutionModes` and selects an OS-offered mode whose
pixel dimensions AND logical dimensions match the request. This removes the
single-entry synthesis ambiguity without weakening validation. The non-HiDPI
path continues to offer its original one mode. The physical monitor timing and
existing mirror/origin transaction remain owned separately from source scaling.

Fresh inventory during the live run showed source68 at5120×2880 pixels,
2560×1440points,60Hz, beside the unchanged built-in3024×1964pixel120Hz panel.
Source-bound capture delivered4K frames and recurring heartbeat acknowledgments.
The user has been asked to confirm size and sharpness; that acceptance and a
HiDPI-specific graceful-removal regression remain pending. Current live movement
samples reached roughly23–27updates/s; this change is not a frame-rate fix.
The gate passed115library,15scenario and3CLI tests (133total), release build and
all-target Clippy;2live capture tests were ignored. The CLI geometry regression
covers native and1920/2560/3008 HiDPI workspace sizes, exact aspect ratio, overflow
and resource-budget rejection. Pattern commands reject the desktop-only option
before USB I/O. HiDPI133-test results do not establish two simultaneous outputs.

Mode-synthesis research used API/observational facts from the primary projects
https://github.com/pasky/hidpi-mirror and
https://pkg.go.dev/github.com/go-macos/virtualdisplay, checked against local
runtime evidence. Their lifecycle claims are scoped to their tested OS/hardware;
our fresh-process removal check remains authoritative for this driver. Typed
CoreFoundation option construction was checked against installed objc2 bindings
and current documentation via Context7. No source bodies from those projects
were copied into the Rust implementation.


### HiDPI size follow-up and cleanup proof

The user reported2560×1440 HiDPI improved the picture but remained slightly small.
That run then stopped cleanly with3653deliveredframes, zero sink errors, unreadable
frames or callback panics, acknowledged shutdown and removal from fresh capture
inventory. A separate process confirmed only the original built-in3024×1964
pixel120Hz display, main and unmirrored. This closes the previously pending
HiDPI-specific graceful-removal check; it does not verify physical unplug recovery.

The next run uses the existing `--hidpi-width 2304` option:2304×1296points,
4608×2592 backing pixels, the same4K60 transport, and capture capped at60fps.
Fresh inventory verified source69 with those exact dimensions and the unchanged
laptop. This makes UI elements roughly11percent larger than2560×1440. Visual
size confirmation and Acer connection details are pending. No source changes or
new test claims accompany this runtime size adjustment. Actual frame delivery
remains below60fps; this is not120Hz output.


### Changed-region delivery: failed first trial and selection correction

The user accepted the2304×1296 workspace size. All three desktops were confirmed
correct after restoring the laptop as main and unmirroring the native Acer.
Fresh inventory reports laptop3024×1964px/1512×982pt at120Hz, native Acer
1920×1080 at165Hz, and owned TV4608×2592px/2304×1296pt at60Hz. The Acer is
connected directly to the Mac; USB-C video through the dock remains unverified.

The first changed-strip experiment failed physical verification: the user reported
trails, corruption, flicker or black output. USB success and unit tests did not
establish image integrity. Full-frame delivery was restored and the user confirmed
it was clean and stable, though still sluggish. Full-frame is again the CLI default;
`--updates damage` is an explicit experimental option.

Source inspection of pinned Vino v3's `video/haar/strip.rs` identified an omitted
selection constraint: Ridge rotates backing buffers in4×4strip regions,256×64pixels.
The first implementation selected individual64×16strips. DamageEncoder now expands
selection to the complete visible region for both incoming updates and idle debt
replays, clipping only at surface edges. The reference's three-phase trailer agrees
with our existing trailer; its `dock_buffers=2` is not grounds to change the phases.
This is a source-supported candidate cause, not yet a physically proven diagnosis.
No reference source bodies were copied.

A new boundary regression checks neighboring regions are excluded, all16siblings
are included, and the final partial region clips correctly for513×65pixels through
three acknowledged logical submissions. Current validation:140tests passed,
2live-capture tests ignored, workspace/all-target Clippy passed, release CLI and
examples built. The corrected live trial is recorded in
`rust-live-hidpi-region-damage.log`; physical confirmation is pending.

The earlier CPU benchmark compared equivalent moving-stripe workloads at4K:
cached-full median5.605ms/p956.378ms versus individual-strip delta
median4.522ms/p955.817ms. Modeled final wire payload was11093472bytes versus
232400bytes. Those delta numbers describe the failed selection, exclude USB,
and must not be treated as a working throughput gain. Region-corrected performance
requires new measurements and physical image-integrity confirmation.

The region-corrected CPU-only benchmark uses the same4K moving-stripe workload
and60warm samples: median4.432ms, p954.784ms, first77.508ms, modeled final
wire795072bytes. Process wall0.64s, user0.36s, sys0.01s, maxRSS94322688bytes.
It ran with the live desktop driver present and no concurrent build; this is not
an isolated-machine or USB throughput test. Process-family memory and agent-token
costs were not measured. Physical confirmation remains pending.


Corrected live result: the user replied **“Clean and smoother”** after dragging a
window and stopping. The run remains active with source72 and unchanged laptop,
Acer and TV sizing/positions, verified in a fresh inventory. This validates the
region-selection correction on this Dell/TV setup during the observed trial;
it does not establish all-dock compatibility or long-term stability. Recent
capture-delivery intervals reached47.2 and51.4updates/s; others were lower.
These are observed callback-delivery rates, not measured panel scanout or a
controlled motion benchmark. The physical timing remains4K60, not120Hz.
Full-frame remains the default and explicit `--updates full` fallback.


### Parallel encoder, bounded overlap,120Hz and remembered layout

Subsequent YouTube testing exposed full-motion costs hidden by moving-window
updates. At2160p video quality (source60fps was not confirmed), the serial live
path delivered roughly15–26 captured updates/s:30–56ms CPU preparation plus
7–10ms USB. Complete-frame synthetic4K motion measured warm medians76.557 and
76.647ms in two60-sample serial runs. Eight bounded scoped encoding workers
reduced corresponding medians to21.575 and23.590ms; p95 remained33.644 and
56.817ms. Each CPU benchmark excludes USB; live desktop/compositor processes
were present, so these are not isolated-machine measurements. The attempted
sampling profile covered dyld startup only and does not establish encoder hot spots.

Cache refresh and framing now borrow retained encoded strips, reuse pixel
allocations, and serialize borrowed content through one record owner. Bounded
stack bit writers replace three growing vectors; a mathematically exact Haar
scale cancellation is checked against the old scaled construction and independent
coefficient goldens. The900-update geometry/replay/drop stress probe reports
zero net retained Rust allocations, with allocation calls reduced from831315
to324120 and peak tracked Rust heap68013836bytes. This excludes native framework
allocations, allocator-retained pages and RSS. Two restricted macOS `leaks` scans
of the earlier live process reported the same288 AppIntents/XPC-cycle allocations,
14400bytes, without growth; this is not a global zero-leak assertion.

CPU and USB formerly ran sequentially. The new delivery owner allows CPU refresh
for the next captured surface while the earlier immutable prepared bytes are in
flight. It commits previous debt/counters only after every USB receipt succeeds,
then stages the refreshed content against that committed debt. Abandoned CPU
tokens force a keyframe; an older acknowledgment cannot revalidate an invalidated
shadow. Async delivery owns one immutable encoded frame per connector and a
sliding window of at most32×64KiB transfer buffers (2MiB). Completion reaping
refills that window from the same retained frame, so frames above2MiB no longer
fall back to synchronous delivery. Keyframes and training retain synchronous
delivery. Both paths share the completion ledger and a two-second frame deadline;
refills never reset that deadline. Encoded frame size remains subject to the
caller output budget, separately from the transfer-window bound.
Idle maintenance polls without blocking, and shutdown drains owned async work
before downstream close markers. Late failures poison the session and preserve
cancellation ownership. Queued and acknowledged capture counts are separate;
only acknowledged captured logical updates drive delivered-fps reporting, with
idle debt and shutdown-black updates excluded.

The controlled GPU-gradient probe paints one owned window and never configures
monitors. Native and egui window bounds verified that it occupied the TV. The
4K60 source produced roughly60 UI callbacks/s and the overlapping pipeline
acknowledged roughly58 captured updates/s for many intervals, though the user
still found it choppy. The advertised CTA timing atEDID0xc1 configures2560×1440
at486290000/4056500Hz (119.879206Hz). Fresh inventory showed the virtual source
at120Hz, preserving4608×2592backing and2304×1296logical points; the live probe
produced roughly118 UI callbacks/s and acknowledgments generally around100–111/s,
with lower intervals. The user confirmed **“much smoother”** with occasional
skips. Neither USB completion nor macOS mode metadata measures physical scanout;
frame pacing remains unfinished. The TV's advertised4K120 DisplayID timing needs
1097.75MHz and is retained in inventory but rejected by Ridge's655.35MHz guard.
The official resolution table distinguishes older4K60 families from newer
DL7400 hardware supporting4K120:
https://support.displaylink.com/knowledgebase/articles/525038-displaylink-display-resolution-support

Position persistence saves exact observed topology, not a hardcoded right-edge
arrangement. Native UUID/vendor/model/serial facts and owned-TV physical EDID,
connector and unique dock USB serial bind positions independently of runtime
IDs. A bootstrap snapshot preserved TV(-2304,-509), Acer(1512,0), Mac(0,0).
Fresh inventories verified exact restoration across source73→74→75, including
mode changes, main designation and unmirrored relationships. The source API uses
one origin-only CG transaction after fresh identity checks. Geometry/topology
changes get separate profiles; missing/duplicate identities and corrupt or
conflicting files prevent guessing or overwriting previous profiles. Atomic
replacement and content-addressed backups live under
`~/Library/Application Support/Dock Capture/layouts.v1`. Native Acer remains a
direct-Mac1920×1080@165Hz display; dock USB-C video is still unverified.

The last successful live gate before subsequent scheduling work passed168tests,
with2live-capture tests ignored, workspace/all-target Clippy and release CLI/examples.
Capture dirty-list parsing is bounded before allocation; unknown/oversized damage
falls back to full. Planar buffers are rejected before contiguous unsafe access.
No vendor process was started and no firmware was written. Independent fresh
inventory showed retired virtual IDs absent, but the same-process SCK removal
query repeatedly timed out; graceful inventory verification is being investigated
without treating query failure as absence or proof of leaked display ownership.


Final dynamic-worker and lifecycle check (2026-10-16): workers claim disjoint
64-slot chunks only for at least512 changed tiles, with at most8 joined workers.
Paired CPU-only runs reduced 4K p95 from17.494/14.156ms to13.937/12.938ms and
1440p p95 from7.614/9.212ms to5.654/6.715ms, with identical payload bytes. Whole
process elapsed gains were mixed. Interactive QoS likewise had mixed results and
remains opt-in, disabled for the live driver. The user confirmed the latest
1440p120 moving-gradient test had skips gone or much reduced. This is subjective
physical confirmation for that workload, not a measurement of unique scanout or
a guarantee for sustained video playback.

The final gate passed175 tests (2 live-capture tests ignored), workspace/all-target
Clippy with warnings denied, and the release CLI build. SCK completion waits now
pump the main run loop for the same request under a bounded deadline. Source76
stopped with exit0, acknowledged dock shutdown, zero unreadable/sink-error/panic
counters, and successful same-process fresh-inventory removal verification.
Source77 restarted at1440p119.879206Hz with logical2304x1296 and exact saved
TV(-2304,-509), Acer(1512,0), Mac(0,0) positions. The driver remains running
without an automatic timeout. No vendor manager or firmware write was used.


Startup/long-session ownership audit: see[memory lifecycle](memory-lifecycle.md).
The hardened build adds native callback autorelease scopes, post-end frame
rejection under the sink mutex, allocation/isize bounds before unsafe pixel
slices, a bounded/coalesced display mailbox, retryable callback unregistration,
terminal failed USB ledgers and bounded stop-input buffering.183tests passed,
with2interactive tests ignored. A240-cycle codec/mock-completion soak processed
36,000updates without added retained allocations after reported warmup;112bytes
of cold initialization remain unexplained. Restricted live leaks reports still
include small framework/XPC allocations and do not prove native leak freedom.
Source78 cleanly stopped (exit0, no unreadable/sink/panic counters, fresh absence);
source79 restored all positions.

User confirmed optimized YouTube playback smoother and clean, then noted softer
text than the Mac display. Current physical1440p119.879 is a real1440p signal on
a4K panel, with additional scaling from the4608x2592 HiDPI desktop. The user
chose to retain1440p rather than switch back to native4K60 and asked for more
even motion. Neither refresh metadata nor average USB acknowledgments proves
uniform120 unique frames. Control polling shares the pipeline mutex and has a
bounded synchronous reply wait; its actual runtime cost must be measured before
changing the essential keepalive dialogue.

Final60s probe closed automatically after7043UI callbacks (~117.33/s). Most
control replies were sub-ms; sampled maximum status11.477ms and heartbeat1.491ms,
with3status requests above8.333ms in458observed requests (includes
startup). These outliers can contribute isolated skips; control stalls are not
fully ruled out. Active acknowledgment intervals were82.8–112.7/s (filtered
above80, includes transitions); typical motion was around100–110/s. The final
gate now passes185tests after2bounded-control-telemetry regressions. No
protocol scheduling changes were made during this measurement.


Lossless/fidelity audit: [image-fidelity.md](image-fidelity.md) records a
rounding-independent production-byte collision, bounded independent diagnostic
decoder/inverse, and the hardware-format gap. Decoder quantization words now
have one owner for both emitted configuration and encoder divisors. Existing
1104B configuration SHA256 is756e65b86b4c242ac12547231fb6753eecbb88f842492400d7eb9427c04472fb.
No lossless wire mode was enabled.189tests/Clippy/fmt passed; offline median
CPU preparation5.583→4.637ms over three alternating pairs, not a live FPS claim.
The live dock disappeared during offline analysis; source80 stopped on an
EP02 I/O error with all transfers reaped. Fresh USB inventory found no dock,
and display inventory showed only the built-in display. Cause is unconfirmed.
