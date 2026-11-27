# Architecture & ZIP64 Design

## Why `ZIP_STORED` (Method 0)?

Zarr chunks are already individually compressed (Blosc/Zstd/LZ4). Wrapping them in `ZIP_DEFLATED` wastes significant CPU for ~0% size reduction and breaks O(1) random chunk seeks. `zarr-archiver` writes every entry with `ZIP_STORED` + **ZIP64** (`large_file(true)`), enabling:
- Archives larger than 4 GiB and >65,535 chunks.
- Instant O(1) random access from `zarr.storage.ZipStore`, `xarray.open_zarr`, and `zarrs_zip`.
- Hardware-accelerated SIMD CRC32 (`crc32fast`) for integrity verification.

## Explicit Directory Entries & Consolidated Metadata

- `ZipWriterStore` automatically emits explicit parent directory entries (e.g. `AirTemp/`) so both `zarr-python` (`ZipStore`) and Rust `zarrs_zip` (`ZipStorageAdapter::list_dir`) discover all groups and arrays cleanly.
- For Zarr v2 output, `zarr-archiver` automatically synthesizes `.zmetadata` (`zarr_consolidated_format: 1`) so `xr.open_zarr(..., consolidated=True)` opens in milliseconds without scanning every ZIP entry.
- All-fill-value chunks (such as empty precipitation tiles or 0-D scalar grid-mapping arrays) are omitted automatically, matching the Zarr specification.
- Output files are written to a sibling hidden `.tmp` file and atomically renamed on completion, ensuring no partial/corrupt archives are ever left behind.

## Format Conversions (`v2 ↔ v3`)

- **v2 → v3**: Promotes `.zattrs["_ARRAY_DIMENSIONS"]` into Zarr v3 `dimension_names` and removes the duplicate attribute for clean `xarray` compatibility.
- **v3 → v2**: Copies Zarr v3 `dimension_names` into `.zattrs["_ARRAY_DIMENSIONS"]` and writes `.zgroup` / `.zarray` / `.zattrs` + `.zmetadata`.
- Supports both directory stores and `.zarr.zip` archives as input (allowing direct `v3.zarr.zip → v2.zarr.zip` conversions).

## Static `musl` Build & Pure-C Blosc

`zarrs`'s `blosc-src` enables optional `snappy` support, which pulls in C++ (`libstdc++`). To guarantee a 100% pure-C + Rust static `x86_64-unknown-linux-musl` binary with zero `libstdc++` dependency, `vendor/snappy_src` provides a tiny pure-C stub patched via `[patch.crates-io]`, while keeping AVX2-accelerated Blosc (`blosclz`, `lz4`, `zlib`, `zstd`) fully enabled.
