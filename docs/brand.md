# RustDisplay · mini brand guide

**More screen. Written in Rust.**

RustDisplay is an experimental, open-source macOS display driver and capture
toolkit. Its identity should feel native, precise and approachable. Describe
tested behavior plainly; keep experimental features and unknowns visible.

## Name and mark

Write **RustDisplay**, one word, with a capital R and D. Use **RD** for the
compact menu-bar label. Internal crate and CLI names remain `dockcap`.

The mark is two overlapping displays: a quiet reference to an extended desktop.
Use the [wordmark](../assets/brand/rustdisplay-wordmark.svg) for the README and
the [square icon](../assets/brand/rustdisplay-icon.svg) where space is limited.
Keep at least one stroke-width of clear space; do not stretch, rotate or add
effects. Minimum sizes: 32px for the icon and 240px for the full wordmark.

## Palette and type

| Colour | Hex | Use |
| --- | --- | --- |
| Ink | `#101820` | Dark surfaces and primary text on light backgrounds |
| Copper | `#E8875B` | Mark and small highlights on ink |
| Paper | `#F3F5F7` | Light text on ink and light surfaces |
| Mist | `#BAC5CF` | Secondary text on ink |

Use the macOS system font in the app and the reader's default font in docs.
Use monospace for commands and measurements. Copper is an accent, not body text
on white. Communicate status with words as well as colour.

## Voice and openness

Short sentences, concrete measurements and honest limits. Prefer “tested at
4K60 on this dock” to “perfect performance.” Never imply lossless output or a
refresh-rate guarantee without evidence.

Code and these original brand assets use the repository's [MIT license](../LICENSE).
Contributions are welcome; this guide is intentionally small and easy to evolve.


## Compatibility names

Use RustDisplay and RD for application branding. Use third-party names only when
they identify compatible hardware, a required vendor application, a documented
wire format or an attributed source. Keep protocol identifiers, license notices
and provenance accurate. Renaming a symbol does not change its implementation
or license. Prefer descriptive internal names that explain ownership and behavior;
do not introduce aliases or opaque names to hide technical dependencies.
