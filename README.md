<p align="center">
  <img src="docs/zarr-archiver-logo.png" alt="zarr-archiver logo" width="220">
</p>

# zarr-archiver

[![CI](https://github.com/sebastiendfortier/zarr-archiver/actions/workflows/ci.yml/badge.svg)](https://github.com/sebastiendfortier/zarr-archiver/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sebastiendfortier/zarr-archiver)](https://github.com/sebastiendfortier/zarr-archiver/releases)
[![License: LGPL-3.0-or-later](https://img.shields.io/badge/license-LGPL--3.0--or--later-blue.svg)](LICENSE)

Fast, multi-threaded, **zero-dependency static CLI** for archiving Zarr v2 and v3 cubes into single-file **ZIP64 `ZipStore`** archives (`ZIP_STORED` for O(1) random chunk access).

Designed for long-term scientific & operational meteorological archives:
- **Zero external codec libraries required to read**: writes 100% standard built-in Zarr codecs (`blosc+zstd+bitshuffle`, `zstd`, `blosc+lz4`, or untouched raw copy). Opens directly with vanilla Python `zarr` (v2 & v3), `xarray.open_zarr(...)`, `zarrs`, or `unzip`.
- **Smart archival defaults**: `zarr-archiver pack in.zarr out.zarr.zip` preserves the input Zarr format (`v2` or `v3`), applies **14-bit IEEE-754 mantissa bitrounding** ($\le 3.1 \times 10^{-5}$ max relative error) to float data variables (keeping coordinates, 1D arrays, and integer/flag arrays 100% lossless), and compresses with **Blosc + Zstd (level 6) + BitShuffle**. Pass `--lossless` for bit-exact recompression or `--mode copy` for ~1.2–1.3 GiB/s raw repacking.
- **Full format matrix**: `v2 → v2`, `v2 → v3`, `v3 → v3`, and `v3 → v2` (automatically converting `_ARRAY_DIMENSIONS` ↔ `dimension_names` and writing consolidated `.zmetadata` for v2).
- **Atomic writes & parallel `unpack` / `verify`**: writes via `.tmp` + atomic rename; `verify` checks ZIP64 CRC32 + decodes every chunk in parallel + optionally compares element-by-element against the source cube.

---

## Installation

### Prebuilt binaries (GitHub Releases)
Download the latest archive from [Releases](https://github.com/sebastiendfortier/zarr-archiver/releases) (Linux static `musl` x86_64/aarch64, macOS arm64/x86_64, Windows static CRT x86_64) and verify with `SHA256SUMS.txt`.

### From source (Cargo)
```bash
cargo install --git https://github.com/sebastiendfortier/zarr-archiver.git
```

---

## Quick Start

```bash
# 1. Recommended archive default: same format, Blosc+Zstd L6 BitShuffle + 14-bit mantissa bitround
zarr-archiver pack cube.zarr cube.zarr.zip

# 2. 100% bit-exact lossless high-compression archive
zarr-archiver pack cube.zarr cube.zarr.zip --lossless

# 3. Maximum practical compression (12-bit or 10-bit mantissa bitround)
zarr-archiver pack cube.zarr cube.zarr.zip --keepbits 12

# 4. Fastest possible lossless single-file repack (~1.2-1.3 GiB/s, no decoding/re-encoding)
zarr-archiver pack cube.zarr cube.zarr.zip --mode copy

# 5. Convert Zarr v2 <-> Zarr v3 ZipStore (works on directories or existing .zarr.zip inputs)
zarr-archiver pack cube_v2.zarr cube_v3.zarr.zip --format v3
zarr-archiver pack cube_v3.zarr.zip cube_v2.zarr.zip --format v2 --lossless

# 6. Verify archive integrity (ZIP64 CRC32 + decode all chunks + optional reference check)
zarr-archiver verify cube.zarr.zip --reference cube.zarr --max-rel-error 1e-4

# 7. Parallel unpack back to directory
zarr-archiver unpack cube.zarr.zip restored.zarr

# 8. Inspect a Zarr directory or ZipStore
zarr-archiver info cube.zarr.zip
```

## Opening the ZipStore in Python (zero external libs)

```python
import xarray as xr
import zarr

# Zarr v2 ZipStore (consolidated .zmetadata is generated automatically)
ds = xr.open_zarr(zarr.storage.ZipStore("cube.zarr.zip", mode="r"), consolidated=True)

# Zarr v3 ZipStore (zarr >= 3)
ds = xr.open_zarr(zarr.storage.ZipStore("cube_v3.zarr.zip", mode="r"), consolidated=False)
```

---

## Benchmarks (Real Operational Weather Cubes)

Measured on an 80-core Xeon Platinum 8380 (`x86-64-v3`) against operational NWP weather cubes (**inputs are already Blosc+LZ4 compressed**, so ratios below are *on top of* LZ4):

| Preset (`blosc-zstd` + `bitshuffle`, preserve format) | Ensemble (92.0 MiB) | Regional (544.1 MiB) | High-Res (6.25–7.54 GiB) | Max Rel Error |
| :--- | :---: | :---: | :---: | :---: |
| `--mode copy` (raw repack) | 92.0 MiB (1.00×) · 0.18s | 544.2 MiB (1.00×) · 0.56s | 7.54 GiB (1.00×) · **8.16s** (947 MiB/s) | 0 (exact) |
| `--lossless` (L6) | 70.2 MiB (1.31×) · 1.66s | 407.6 MiB (**1.34×**) · 6.7s | 4.41 GiB (**1.42×**) | 0 (lossless) |
| **Default** (`--keepbits 14 --level 6`) | 58.5 MiB (**1.57×**) | 318.1 MiB (**1.71×**) · 6.5s | — | $\le 3.1 \times 10^{-5}$ |
| `--keepbits 12` | 54.8 MiB (**1.68×**) | 286.8 MiB (**1.90×**) · 6.0s | 3.11 GiB (**2.01×**) | $\le 1.2 \times 10^{-4}$ |
| `--keepbits 10` | 48.4 MiB (**1.90×**) | 249.6 MiB (**2.18×**) · 5.9s | — | $\le 4.9 \times 10^{-4}$ |
| `--keepbits 8` | 41.0 MiB (**2.25×**) | 210.1 MiB (**2.59×**) · 5.9s | — | $\le 2.0 \times 10^{-3}$ |

## Documentation

- [Architecture & ZIP64 Design](docs/architecture.md)
- [Compression & BitRound Precision Guide](docs/compression-guide.md)
- [Changelog](CHANGELOG.md)
- [Contributing](CONTRIBUTING.md)
- [Security Policy](SECURITY.md)

## License

Licensed under the [GNU Lesser General Public License v3.0 or later (LGPL-3.0-or-later)](LICENSE). See [LICENSE](LICENSE) and [COPYING](COPYING).
