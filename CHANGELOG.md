# Changelog

All notable changes to `zarr-archiver` are documented in this file.

## [0.2.0] - 2026-11-26

### Changed
- Default `pack` settings tuned from real operational weather cube benchmarks:
  - `--format preserve` (keeps input Zarr v2/v3 format)
  - `--codec blosc-zstd --level 6 --shuffle bit`
  - `--keepbits 14` (IEEE-754 mantissa bitrounding on float data variables, max relative error $\le 3.1 \times 10^{-5}$; coordinates, 1D arrays, and integer/flag arrays stay 100% lossless)
- Added `--lossless` flag to disable bitrounding cleanly (`conflicts_with = "keepbits"`).
- Added GitHub Actions CI (`fmt`, `clippy`, `test`, Python `zarr` + `xarray` interop) and cross-platform static/native release workflow (Linux musl x86_64/aarch64, macOS arm64/x86_64, Windows static CRT x86_64).
- Added comprehensive documentation (`docs/`) and dual MIT/Apache-2.0 licenses.

## [0.1.0] - 2026-11-26

### Added
- Initial release: `pack`, `unpack`, `verify`, and `info` subcommands.
- Full Zarr format matrix (`v2 -> v2`, `v2 -> v3`, `v3 -> v3`, `v3 -> v2`) with automatic `_ARRAY_DIMENSIONS` / `dimension_names` and v2 `.zmetadata` consolidation.
- Fast `--mode copy` (~1.2–1.3 GiB/s) and parallel `unpack` / `verify`.
- Pure-C `snappy_src` stub for zero-dependency static `x86_64-unknown-linux-musl` (`x86-64-v3`) builds.
