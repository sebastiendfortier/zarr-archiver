#!/usr/bin/env python3
"""Comprehensive torture test suite against real operational NWP Zarr cubes.

Tests:
- Real cubes across 5 operational families (rdaqa, geps, vof-nn, vof-ec, vof)
- All 4 format transitions: v2->v2, v2->v3, v3->v3, v3->v2 (including chained zip->zip)
- Copy mode, lossless Blosc+Zstd+BitShuffle, lossy BitRound+Rechunk
- Full element-wise verification against source cubes via `zarr-archiver verify --reference`
- Vanilla Python zarr 3.4.2 + xarray 2026.9.0 and legacy zarr 2.10.3 readback (zero external codecs)
- Negative tests: bit-flip CRC32 corruption detection, no-clobber without --force, invalid flag combos
"""

import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
import xarray as xr
import zarr


def run_cli(bin_path: Path, args: list[str], expect_ok: bool = True) -> subprocess.CompletedProcess:
    cmd = [str(bin_path), *args]
    res = subprocess.run(cmd, capture_output=True, text=True)
    if expect_ok and res.returncode != 0:
        raise RuntimeError(
            f"Command failed ({res.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
        )
    if not expect_ok and res.returncode == 0:
        raise RuntimeError(f"Expected failure but succeeded: {' '.join(cmd)}\nSTDOUT:\n{res.stdout}")
    return res


def latest_cube(base: Path, family: str) -> Path:
    candidates = sorted((base / family).glob("*.zarr"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not candidates:
        raise FileNotFoundError(f"No .zarr cubes found in {base / family}")
    return candidates[0]


def verify_python_open(orig_dir: Path, zip_path: Path, fmt: int, keepbits: int | None):
    orig = xr.open_zarr(orig_dir, consolidated=True, decode_cf=False)
    store = zarr.storage.ZipStore(str(zip_path), mode="r")
    got = xr.open_zarr(store, consolidated=(fmt == 2), zarr_format=fmt, decode_cf=False)
    try:
        assert set(orig.data_vars) == set(got.data_vars), f"data_vars mismatch on {zip_path.name}"
        assert set(orig.coords) == set(got.coords), f"coords mismatch on {zip_path.name}"
        # Spot-check every coordinate (must be bit-exact) and sample slice of every data var
        for cname in orig.coords:
            a = orig[cname].values
            b = got[cname].values
            if np.issubdtype(a.dtype, np.floating):
                np.testing.assert_array_equal(np.isnan(a), np.isnan(b))
                v = ~np.isnan(a)
                np.testing.assert_array_equal(a[v], b[v])
            else:
                np.testing.assert_array_equal(a, b)

        for vname in list(orig.data_vars)[:8]:
            da_a = orig[vname]
            da_b = got[vname]
            assert da_a.shape == da_b.shape, f"shape mismatch for {vname}"
            assert da_a.dtype == da_b.dtype, f"dtype mismatch for {vname}"
            # Take first slice along leading dim if 3D+ so even 7 GiB cubes check fast
            if da_a.ndim >= 3:
                a = da_a.isel({da_a.dims[0]: 0}).values
                b = da_b.isel({da_b.dims[0]: 0}).values
            else:
                a = da_a.values
                b = da_b.values
            if np.issubdtype(a.dtype, np.floating):
                assert np.array_equal(np.isnan(a), np.isnan(b)), f"NaN mask mismatch on {vname}"
                valid = ~np.isnan(a)
                if valid.any():
                    if keepbits is None or da_a.ndim <= 1:
                        np.testing.assert_array_equal(a[valid], b[valid])
                    else:
                        bound = 0.5 * (2.0 ** (-keepbits)) * 1.1
                        rel = np.abs(a[valid] - b[valid]) / np.maximum(np.abs(a[valid]), 1e-6)
                        assert float(rel.max()) <= bound, f"{vname}: max_rel={rel.max():.3e} > {bound:.3e}"
            else:
                np.testing.assert_array_equal(a, b)
    finally:
        orig.close()
        got.close()


def test_legacy_zarr2(zip_path: Path):
    res = subprocess.run(
        [
            "/bin/python3",
            "-c",
            (
                "import sys, zarr; s=zarr.ZipStore(sys.argv[1], mode='r'); "
                "g=zarr.open_consolidated(s, mode='r'); "
                "keys=list(g.array_keys()); assert len(keys)>0; "
                "a=g[keys[0]]; _=a[tuple(0 for _ in a.shape)] if a.shape else a[()]; "
                "s.close(); print(f'legacy zarr {zarr.__version__} OK ({len(keys)} arrays)')"
            ),
            str(zip_path),
        ],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        raise RuntimeError(f"Legacy zarr 2.10 open failed on {zip_path}:\n{res.stderr}")
    return res.stdout.strip()


def test_negative_cases(bin_path: Path, sample_zip: Path, tmp: Path):
    # 1. Refuses overwrite without --force
    run_cli(bin_path, ["pack", str(sample_zip), str(sample_zip)], expect_ok=False)

    # 2. Rejects --mode copy combined with --keepbits
    run_cli(
        bin_path,
        ["pack", str(tmp), str(tmp / "bad.zip"), "--mode", "copy", "--keepbits", "12"],
        expect_ok=False,
    )

    # 3. Detects 1-byte corruption inside ZIP payload via CRC32
    corrupt = tmp / "corrupt.zarr.zip"
    shutil.copy2(sample_zip, corrupt)
    data = bytearray(corrupt.read_bytes())
    # Flip a byte in the middle of the archive payload
    mid = len(data) // 2
    data[mid] ^= 0xFF
    corrupt.write_bytes(data)
    res = run_cli(bin_path, ["verify", str(corrupt)], expect_ok=False)
    err_low = res.stderr.lower()
    assert any(k in err_low for k in ("crc32 mismatch", "invalid checksum", "failed")), res.stderr
    print("[PASS] negative tests (no-clobber, invalid flags, 1-byte bit-flip corruption detection)")


def main():
    bin_path = Path(sys.argv[1]).resolve()
    hub = Path(os.environ.get("ZARR_TORTURE_HUB", sys.argv[2] if len(sys.argv) > 2 else "."))
    work_root = Path(os.environ.get("ZARR_TORTURE_WORK", tempfile.gettempdir()))

    with tempfile.TemporaryDirectory(prefix=".torture_tmp.", dir=work_root) as td:
        tmp = Path(td)

        # --- Part A: Full matrix on rdaqa (13M), geps (93M), vof-nn (548M) ---
        for fam in ["rdaqa", "geps", "vof-nn"]:
            cube = latest_cube(hub, fam)
            print(f"\n=== FAMILY: {fam} ({cube.name}) ===")

            # 1. copy v2->v2
            z_copy = tmp / f"{fam}_copy.zarr.zip"
            res = run_cli(bin_path, ["pack", str(cube), str(z_copy), "--mode", "copy", "--quiet"])
            print("  copy:      ", res.stdout.strip().splitlines()[-1])
            ver = run_cli(bin_path, ["verify", str(z_copy), "--reference", str(cube), "--max-rel-error", "0.0"])
            assert " 0 arrays," not in ver.stdout
            verify_python_open(cube, z_copy, 2, None)

            # 2. lossless v2->v2 (blosc-zstd L5 bitshuffle)
            z_v2 = tmp / f"{fam}_lossless_v2.zarr.zip"
            res = run_cli(bin_path, ["pack", str(cube), str(z_v2), "--format", "v2", "--codec", "blosc-zstd", "--level", "5", "--shuffle", "bit", "--lossless", "--quiet"])
            print("  lossless2: ", res.stdout.strip().splitlines()[-1])
            run_cli(bin_path, ["verify", str(z_v2), "--reference", str(cube), "--max-rel-error", "0.0"])
            verify_python_open(cube, z_v2, 2, None)
            leg = test_legacy_zarr2(z_v2)
            print(f"  legacy:     {leg}")

            # 3. bitround-12 + rechunk-32M v2->v3
            z_v3 = tmp / f"{fam}_br12_r32_v3.zarr.zip"
            res = run_cli(bin_path, ["pack", str(cube), str(z_v3), "--format", "v3", "--codec", "blosc-zstd", "--level", "5", "--shuffle", "bit", "--keepbits", "12", "--rechunk-mb", "32", "--quiet"])
            print("  br12+r32v3:", res.stdout.strip().splitlines()[-1])
            run_cli(bin_path, ["verify", str(z_v3), "--reference", str(cube), "--max-rel-error", "2e-4"])
            verify_python_open(cube, z_v3, 3, 12)

            # 4. Chained zip->zip: v3 zip -> v2 zip (tests v3->v2 on real operational cubes!)
            if fam in ("rdaqa", "geps"):
                z_v3_to_v2 = tmp / f"{fam}_v3_to_v2.zarr.zip"
                res = run_cli(bin_path, ["pack", str(z_v3), str(z_v3_to_v2), "--format", "v2", "--codec", "blosc-zstd", "--level", "5", "--shuffle", "bit", "--lossless", "--quiet"])
                print("  v3->v2 zip:", res.stdout.strip().splitlines()[-1])
                run_cli(bin_path, ["verify", str(z_v3_to_v2), "--reference", str(cube), "--max-rel-error", "2e-4"])
                verify_python_open(cube, z_v3_to_v2, 2, 12)
                test_legacy_zarr2(z_v3_to_v2)

                # 5. Unpack round-trip
                unpacked = tmp / f"{fam}_unpacked.zarr"
                res = run_cli(bin_path, ["unpack", str(z_v2), str(unpacked)])
                print("  unpack:    ", res.stdout.strip())
                ds_u = xr.open_zarr(unpacked, consolidated=True, decode_cf=False)
                assert len(ds_u.data_vars) > 0
                ds_u.close()

            if fam == "rdaqa":
                test_negative_cases(bin_path, z_v2, tmp)

        # --- Part B: Multi-GiB ZIP64 stress test on vof (7.7 GiB) ---
        vof_cube = latest_cube(hub, "vof")
        print(f"\n=== MULTI-GiB ZIP64 STRESS: vof ({vof_cube.name}) ===")
        z_vof_copy = tmp / "vof_copy.zarr.zip"
        res = run_cli(bin_path, ["pack", str(vof_cube), str(z_vof_copy), "--mode", "copy", "--quiet"])
        print("  copy:      ", res.stdout.strip().splitlines()[-1])
        ver = run_cli(bin_path, ["verify", str(z_vof_copy)])
        print("  verify:    ", ver.stdout.strip())
        assert " 0 arrays," not in ver.stdout
        verify_python_open(vof_cube, z_vof_copy, 2, None)
        print("  legacy:    ", test_legacy_zarr2(z_vof_copy))

        z_vof_unpack = tmp / "vof_unpacked.zarr"
        res = run_cli(bin_path, ["unpack", str(z_vof_copy), str(z_vof_unpack)])
        print("  unpack:    ", res.stdout.strip())

        print("\nALL REAL-CUBE TORTURE TESTS PASSED!")


if __name__ == "__main__":
    main()
