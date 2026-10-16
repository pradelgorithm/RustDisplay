# RustDisplay codec library

Platform-independent encoding and diagnostic reconstruction, written in Rust.
This crate uses `std`, `thiserror` and `wide` for integer SIMD; it has no capture, USB, native
framework, thread scheduling, firmware, or vendor binary dependency. Unsafe Rust
is forbidden in this crate. Dependency implementations retain their own policies.
`wide` 0.7 preserves the workspace's Rust 1.82 minimum and provides portable
integer operations with target-specific implementations. Current measurements
cover Apple Silicon only; other targets need their own validation.

```sh
cargo test -p dockcap-codec --locked
cargo clippy -p dockcap-codec --all-targets --locked -- -D warnings
```

`RidgeProfile` owns matched encoder quantization and decoder configuration words.
`haar` encodes Ridge strips. `haar::diagnostic` reconstructs coefficients and RGB
under explicitly selected rounding assumptions; it is not a firmware emulator.
`raw16` and `raw_bytes` encode separately recovered command families. Both Ridge
profiles are lossy; raw byte round trips do not establish dock compatibility.

The host driver uses this same crate through `dockcap::displaylink::codec`.
`dockcap-lab` imports it directly for comparisons. There is one implementation,
not a platform fork. Full frame assembly and acknowledged update tracking remain
in `dockcap::displaylink::video`.

An opt-in `experimental-prefix-packing` feature selects the bounded four-token
prefix-offset packer. It preserves the wire grammar but was slower in the measured
Apple Silicon workloads, so it is disabled by default. `haar::PACKING_NAME` reports
the selection from the codec owner; the laboratory's `encode_bench` includes it
in JSON output. No codec registry or runtime selection is involved.

```sh
cargo test --locked -p dockcap-codec --features experimental-prefix-packing
cargo run --release --locked -p dockcap-lab --features experimental-prefix-packing --bin encode_bench -- --profile chroma-detail 3840 2160 desktop 120 damage-full-motion
```

Cargo features unify across a build's dependency graph. An all-features workspace
build also selects this experiment; use default-feature builds for the normal
driver. See [measurements and isolated comparison commands](../../docs/encoder-performance.md).

See [contribution boundaries](../../CONTRIBUTING.md) and
[image fidelity](../../docs/image-fidelity.md) before proposing another mode.
