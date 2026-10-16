# Research candidates for the existing Ridge encoder

Public literature checked on 2026-10-16. These are research directions, not
evidence of Dell firmware support or measured RustDisplay speedups. The current
Ridge token grammar is fixed; it is not a general configurable Huffman decoder.
Changing the compressed representation requires separate decoder evidence.

## Most relevant compatible experiment: parallel bit positions

[Parallel Prefix Sum with SIMD](https://arxiv.org/abs/2312.14874) was uploaded
in December 2023; the paper itself identifies ADMS 2020. It studies SIMD scans,
cache-sized partitions and memory traffic. It is foundational rather than new
2026 research. Our experimental adaptation uses these offsets:

For token bits `b[i]` and lengths `l[i]`, calculate the exclusive offsets
`o[i] = sum(l[j], j < i)`. For 64-bit output words, the destination is
`word[i] = floor(o[i] / 64)` and the shift is `o[i] mod 64`.

This separates token discovery from placement and exposes parallel work while
preserving every wire bit. It does **not** permit unsynchronized writes to shared
words: tokens crossing word boundaries need explicit contributions and an owned
OR reduction, and shifts by 64 must be handled separately. A bounded per-row
scratch representation and exact byte comparisons are required. Extra passes,
temporary writes and scan overhead may outweigh any benefit on small AC rows.
Two bounded Rust variants were implemented and measured: eight-token indexed
placement, then four-token `u128` packing that avoids indexed scratch writes.
Both matched scalar bytes, but used more CPU than the existing three-token packer
in the completed Apple Silicon comparisons. The four-token version remains
available behind the disabled-by-default `experimental-prefix-packing` feature;
the eight-token prototype is retained only in external analysis artifacts.
See [encoder measurements](encoder-performance.md) for results and reproduction.
This is a small CPU prefix-offset adaptation, not a GPU or full SIMD scan port.

[Revisiting Huffman Coding: Toward Extreme Performance on Modern GPU
Architectures](https://arxiv.org/abs/2010.10039), October 2020, studies parallel
codeword merging and GPU memory use. The transferable idea is merging existing
tokens rather than changing their codes. Our bounded three-token packer already
uses ordinary concatenation algebra; it was developed before this literature
search and is not an implementation of that GPU paper.

For LSB-first tokens whose combined length fits the accumulator, concatenation is
`(a, la) combine (b, lb) = (a OR (b << la), la + lb)`.
Our existing AC tokens occupy at most 20 bits, so three fit within 60 bits.
Wider reductions need explicit multiword ownership and overflow handling.

## Recent work and its applicability

| Paper | Finding | RustDisplay assessment |
| --- | --- | --- |
| [PivCo-Huffman, June 2026](https://arxiv.org/abs/2606.05765) | Wavelet-tree-style bitmaps expose SIMD encoding and decoding; the paper includes M4 measurements. | Its per-node representation has a different wire format. Study the SIMD primitives, but do not send its output to the existing Ridge decoder. Decode throughput is not evidence of our encoder CPU savings. |
| [Single-Stage Huffman Encoder for ML Compression, January 2026](https://arxiv.org/abs/2601.10673) | Shared precomputed codebooks remove frequency analysis and tree construction from the critical path. | The reuse principle matches our existing compile-time exact token tables. This is not a new optimization opportunity unless another repeated setup cost is observed. Learned replacement tables would change decoder semantics. |
| [NeuralZip: Reusable Setup for Fast Lossless Compression, October 2026](https://arxiv.org/abs/2610.09916) | Reuses compression setup for floating-point model exponent distributions. | Recent preprint, but its tensor representation and reported speedups do not transfer directly to BGRA/Ridge. Reuse immutable setup; retain existing codes. |
| [Lossless 4:2:0 Screen Content Coding Using Luma-Guided Soft Context Formation, August 2025](https://arxiv.org/abs/2508.18968) | Screen-content prediction and arithmetic coding reduce bitrate for the studied YCbCr inputs. | Requires a different decoder. Losslessness of an already subsampled 4:2:0 input does not establish lossless original RGB. Not a drop-in route to sharper dock output or lower CPU. |
| [Accelerating Discrete Wavelet Transforms on GPUs, May 2017](https://arxiv.org/abs/1705.08266) | Fuses horizontal/vertical lifting stages and studies arithmetic reduction. | Suggests transform fusion and reduced memory traffic. The exact Ridge Haar transform, rounding and band order must remain unchanged. GPU synchronization/readback and total energy need measurement. |

## Decision and target

The CPU prefix-offset experiment did not beat the existing default. Keep the
three-token packer for normal builds and require an equivalent completed-task
win before promoting the experimental path. Both implementations are Rust and
share the token grammar; no Python/C/C++ runtime was added. GPU work remains a
separate implementation question, with synchronization and energy costs unmeasured.

A 70% total CPU reduction means a 3.33x overall speedup. Amdahl's law gives
`new CPU / old CPU = (1 - f) + f / s`, where `f` is the original CPU fraction
affected and `s` its speedup. Even an infinitely fast stage cannot remove more
than its original fraction. Profile the optimized complete driver before
projecting encoder-only results onto capture, scaling, USB or the whole system.
