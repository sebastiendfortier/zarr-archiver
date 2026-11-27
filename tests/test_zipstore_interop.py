#!/usr/bin/env python3
"""End-to-end interoperability tests for zarr-archiver ZipStores.

Tests all four format transitions (v2->v2, v2->v3, v3->v3, v3->v2),
lossless copy mode, bitround lossy compression, rechunking, unpack, and verify,
checking that every generated ZipStore opens cleanly in vanilla zarr + xarray
with ZERO external codec libraries.
"""

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np
import xarray as xr
import zarr


def run_cli(bin_path: Path, args: list[str]) -> subprocess.CompletedProcess:
    cmd = [str(bin_path), *args]
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(
            f"Command failed ({res.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
        )
    return res


def make_weather_dataset() -> xr.Dataset:
    rng = np.random.default_rng(42)
    nt, ny, nx = 6, 45, 70  # intentionally non-multiples of chunk size to test edge chunks!
    t = np.arange(nt, dtype=np.int64)
    lat = np.linspace(40.0, 60.0, ny, dtype=np.float64)
    lon = np.linspace(-100.0, -60.0, nx, dtype=np.float64)

    # Smooth meteorological-like temperature field + NaN mask
    yy, xx = np.meshgrid(np.linspace(0, 3.14, ny), np.linspace(0, 3.14, nx), indexing="ij")
    temp = np.empty((nt, ny, nx), dtype=np.float32)
    for k in range(nt):
        temp[k] = 273.15 + 20.0 * np.sin(yy + 0.2 * k) * np.cos(xx) + rng.normal(0, 0.05, (ny, nx))
    temp[:, 0:3, 0:4] = np.nan

    flags = rng.integers(0, 10, size=(nt, ny, nx), dtype=np.int16)

    ds = xr.Dataset(
        {
            "AirTemp": (("time", "lat", "lon"), temp, {"units": "K", "long_name": "Air Temperature"}),
            "Flags": (("time", "lat", "lon"), flags, {"long_name": "Quality flags"}),
        },
        coords={
            "time": ("time", t, {"units": "hours since 2026-01-01"}),
            "lat": ("lat", lat, {"units": "degrees_north"}),
            "lon": ("lon", lon, {"units": "degrees_east"}),
        },
        attrs={"title": "Synthetic weather test cube", "institution": "example"},
    )
    return ds


def open_zip_xarray(zip_path: Path, zarr_format: int) -> xr.Dataset:
    store = zarr.storage.ZipStore(str(zip_path), mode="r")
    if zarr_format == 2:
        return xr.open_zarr(store, consolidated=True, zarr_format=2, decode_cf=False)
    return xr.open_zarr(store, consolidated=False, zarr_format=3, decode_cf=False)


def check_datasets(orig: xr.Dataset, got: xr.Dataset, keepbits: int | None):
    assert set(orig.data_vars) == set(got.data_vars), (orig.data_vars, got.data_vars)
    assert set(orig.coords) == set(got.coords), (orig.coords, got.coords)
    assert got.attrs.get("title") == orig.attrs["title"]

    # Coordinates and integer arrays must always be bit-exact!
    for cname in orig.coords:
        np.testing.assert_array_equal(orig[cname].values, got[cname].values)
    np.testing.assert_array_equal(orig["Flags"].values, got["Flags"].values)

    a = orig["AirTemp"].values
    b = got["AirTemp"].values
    assert np.array_equal(np.isnan(a), np.isnan(b)), "NaN mask mismatch!"
    valid = ~np.isnan(a)
    if keepbits is None:
        np.testing.assert_array_equal(a[valid], b[valid])
    else:
        bound = 0.5 * (2.0 ** (-keepbits)) * 1.05
        rel = np.abs(a[valid] - b[valid]) / np.maximum(np.abs(a[valid]), 1e-6)
        max_rel = float(rel.max())
        assert max_rel <= bound, f"max_rel={max_rel:.3e} > bound={bound:.3e}"


def main():
    bin_path = Path(sys.argv[1]).resolve()
    ds = make_weather_dataset()
    encoding_v2 = {
        "AirTemp": {"chunks": (3, 16, 16)},
        "Flags": {"chunks": (3, 16, 16)},
    }
    encoding_v3 = {
        "AirTemp": {"chunks": (3, 16, 16)},
        "Flags": {"chunks": (3, 16, 16)},
    }

    with tempfile.TemporaryDirectory(prefix="zarr_archiver_test_") as td:
        tmp = Path(td)
        v2_dir = tmp / "in_v2.zarr"
        v3_dir = tmp / "in_v3.zarr"
        ds.to_zarr(v2_dir, zarr_format=2, consolidated=True, encoding=encoding_v2)
        ds.to_zarr(v3_dir, zarr_format=3, consolidated=False, encoding=encoding_v3)

        cases = [
            # (name, src, args, expected_fmt, keepbits)
            ("v2_default_keepbits14", v2_dir, [], 2, 14),
            ("v2_copy", v2_dir, ["--mode", "copy"], 2, None),
            ("v2_to_v2_lossless", v2_dir, ["--format", "v2", "--codec", "blosc-zstd", "--level", "5", "--lossless"], 2, None),
            ("v2_to_v2_bitround12_rechunk", v2_dir, ["--format", "v2", "--keepbits", "12", "--rechunk-mb", "1"], 2, 12),
            ("v2_to_v3_lossless", v2_dir, ["--format", "v3", "--codec", "blosc-zstd", "--level", "5", "--lossless"], 3, None),
            ("v2_to_v3_bitround12_rechunk", v2_dir, ["--format", "v3", "--keepbits", "12", "--rechunk-mb", "1"], 3, 12),
            ("v3_to_v3_lossless", v3_dir, ["--format", "v3", "--codec", "zstd", "--level", "5", "--lossless"], 3, None),
            ("v3_to_v2_lossless", v3_dir, ["--format", "v2", "--codec", "blosc-zstd", "--level", "5", "--lossless"], 2, None),
            ("v3_to_v2_bitround14", v3_dir, ["--format", "v2", "--keepbits", "14"], 2, 14),
        ]

        for name, src, extra, exp_fmt, kb in cases:
            out_zip = tmp / f"{name}.zarr.zip"
            run_cli(bin_path, ["pack", str(src), str(out_zip), "--quiet", *extra])

            # Verify with zarr-archiver verify --reference
            ver_args = ["verify", str(out_zip), "--reference", str(src)]
            if kb is None:
                ver_args += ["--max-rel-error", "0.0"]
            else:
                ver_args += ["--max-rel-error", str(0.5 * (2.0 ** (-kb)) * 1.1)]
            ver_res = run_cli(bin_path, ver_args)
            assert " 0 arrays," not in ver_res.stdout, f"verify found 0 arrays! {ver_res.stdout}"
            assert " 0 chunks decoded" not in ver_res.stdout, f"verify decoded 0 chunks! {ver_res.stdout}"

            # Verify with vanilla xarray + zarr.storage.ZipStore (zero external libs!)
            got = open_zip_xarray(out_zip, exp_fmt)
            check_datasets(ds, got, kb)
            got.close()
            print(f"[PASS] {name} ({out_zip.stat().st_size} bytes)")

        # Test unpack round-trip
        unpacked = tmp / "unpacked_v2.zarr"
        run_cli(bin_path, ["unpack", str(tmp / "v2_to_v2_lossless.zarr.zip"), str(unpacked)])
        got_unpacked = xr.open_zarr(unpacked, consolidated=True, zarr_format=2, decode_cf=False)
        check_datasets(ds, got_unpacked, None)
        got_unpacked.close()
        print("[PASS] unpack round-trip")

        # Test info subcommand on both dir and zip
        run_cli(bin_path, ["info", str(tmp / "v2_to_v3_lossless.zarr.zip")])
        print("[PASS] info subcommand")

    print("\nALL INTEROP TESTS PASSED!")


if __name__ == "__main__":
    main()
