# Compression & BitRound Precision Guide

## How BitRound Works (Zero External Libs on Read)

`zarr-archiver` implements exact IEEE-754 round-to-nearest-even mantissa bitrounding (identical to `numcodecs.BitRound` / `xbitinfo`):
- For `float32` (23-bit mantissa), `--keepbits k` rounds the bottom `23 - k` mantissa bits to zero while preserving `NaN`, `±Inf`, `±0.0`, and subnormals.
- Because the transform is applied **in-place to the float values before standard `blosc(zstd, bitshuffle)` encoding**, the stored array is 100% standard Zarr. Readers require **zero external codecs or plugins** forever — critical for long-term/legal archives.
- **Coordinates, 1D arrays, and integer/boolean/flag arrays are never bitrounded** — they always remain 100% bit-exact lossless.

## Choosing `--keepbits`

| `--keepbits` | Max Relative Error ($0.5 \cdot 2^{-k}$) | Typical Precision on 300 K Temp | Typical Ratio vs LZ4 |
| :---: | :---: | :---: | :---: |
| `--lossless` (23) | `0` (bit-exact) | exact | 1.3–1.5× |
| **`14` (default)** | $\le 3.05 \times 10^{-5}$ (0.003%) | $\pm 0.009\text{ K}$ | **1.6–1.7×** |
| `12` | $\le 1.22 \times 10^{-4}$ (0.012%) | $\pm 0.037\text{ K}$ | **1.7–2.0×** |
| `10` | $\le 4.88 \times 10^{-4}$ (0.049%) | $\pm 0.15\text{ K}$ | **1.9–2.2×** |
| `8` | $\le 1.95 \times 10^{-3}$ (0.20%) | $\pm 0.59\text{ K}$ | **2.2–2.6×** |

## When to Use `--rechunk-mb`

- If your source Zarr already has ~1–4 MiB chunks (typical of operational NWP cubes), **leave `--rechunk-mb` unset**: Blosc already splits chunks into cache-sized internal blocks, and keeping ~2 MiB chunks gives better compression AND ~5–7× faster multi-core throughput.
- Use `--rechunk-mb 16` or `32` when archiving cubes with **very tiny chunks** (e.g. <128 KiB per chunk) to reduce ZIP entry count and give Zstd enough context.
