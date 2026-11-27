# Contributing to `zarr-archiver`

## Local development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Interoperability tests (Python `zarr` + `xarray`)

```bash
cargo build --release
python3 tests/test_zipstore_interop.py target/release/zarr-archiver
```

## Release process

1. Bump `version` in `Cargo.toml` and update `CHANGELOG.md`.
2. Commit and push to `main`.
3. Tag `vX.Y.Z` and push the tag — GitHub Actions automatically builds and publishes Linux (static musl x86_64/aarch64), macOS (arm64/x86_64), and Windows (static CRT x86_64) release archives with `SHA256SUMS.txt`.
