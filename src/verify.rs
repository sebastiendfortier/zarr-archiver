//! Parallel integrity & Zarr-level verification of a `.zarr.zip` (`ZipStore`).

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use zarrs::array::codec::CodecOptions;
use zarrs::array::{Array, DataType};
use zarrs::node::{Node, NodeMetadata};
use zarrs_filesystem::FilesystemStore;
use zarrs_storage::ReadableListableStorageTraits;
use zarrs_zip::ZipStorageAdapter;
use zip::ZipArchive;

pub struct VerifySummary {
    pub zip_entries_checked: u64,
    pub zip_bytes_checked: u64,
    pub arrays_checked: usize,
    pub chunks_decoded: u64,
    pub max_abs_error: f64,
    pub max_rel_error: f64,
    pub elapsed_secs: f64,
}

fn collect_array_paths(node: &Node, out: &mut Vec<String>) {
    match node.metadata() {
        NodeMetadata::Array(_) => out.push(node.path().as_str().to_string()),
        NodeMetadata::Group(_) => {
            for child in node.children() {
                collect_array_paths(child, out);
            }
        }
    }
}

/// Verify ZIP64 CRC32 of every entry, decode every Zarr array chunk in parallel,
/// and optionally compare values element-by-element against a reference Zarr directory.
pub fn verify_zip(
    zip_path: &Path,
    reference_dir: Option<&Path>,
    max_rel_error_tol: Option<f64>,
) -> Result<VerifySummary> {
    let start = Instant::now();

    // Phase 1: Parallel ZIP64 CRC32 check of all entries.
    let total_entries = {
        let f = File::open(zip_path)
            .with_context(|| format!("failed to open {}", zip_path.display()))?;
        let z = ZipArchive::new(f)
            .with_context(|| format!("failed to open ZIP archive {}", zip_path.display()))?;
        z.len()
    };

    let zip_bytes = AtomicU64::new(0);
    let indices: Vec<usize> = (0..total_entries).collect();
    let batch_size = (total_entries / rayon::current_num_threads().max(1)).clamp(1, 256);

    indices
        .par_chunks(batch_size)
        .try_for_each(|batch| -> Result<()> {
            let f = File::open(zip_path)?;
            let mut z = ZipArchive::new(f)?;
            let mut buf = Vec::new();
            for &idx in batch {
                let mut entry = z.by_index(idx)?;
                if entry.is_dir() {
                    continue;
                }
                let expected_crc = entry.crc32();
                buf.clear();
                entry.read_to_end(&mut buf)?;
                let actual_crc = crc32fast::hash(&buf);
                if actual_crc != expected_crc {
                    anyhow::bail!(
                        "CRC32 mismatch on entry '{}': expected {expected_crc:#010x}, got {actual_crc:#010x}",
                        entry.name()
                    );
                }
                zip_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
            Ok(())
        })?;

    // Phase 2: Open as a Zarr ZipStore via zarrs_zip and validate hierarchy + decode chunks.
    let parent = zip_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = zip_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid zip path: {}", zip_path.display()))?;

    let fs_store = Arc::new(FilesystemStore::new(parent)?);
    let zip_key = zarrs_storage::StoreKey::new(file_name.to_string_lossy().as_ref())?;
    let zip_store: Arc<dyn ReadableListableStorageTraits> =
        Arc::new(ZipStorageAdapter::new(fs_store, zip_key)?);

    let root = Node::open(&zip_store, "/")
        .with_context(|| format!("failed to open Zarr root in {}", zip_path.display()))?;
    let mut array_paths = Vec::new();
    collect_array_paths(&root, &mut array_paths);

    // Fallback for ZipStores written without explicit directory entries (e.g. zarr-python ZipStore):
    // scan ZIP entries for `.zarray` / `zarr.json` array metadata files.
    if array_paths.is_empty() {
        let f = File::open(zip_path)?;
        let z = ZipArchive::new(f)?;
        for name in z.file_names() {
            if let Some(prefix) = name.strip_suffix("/.zarray") {
                array_paths.push(format!("/{prefix}"));
            } else if name == ".zarray" {
                array_paths.push("/".to_string());
            } else if let Some(prefix) = name.strip_suffix("/zarr.json") {
                let candidate = format!("/{prefix}");
                if Array::open(zip_store.clone(), &candidate).is_ok() {
                    array_paths.push(candidate);
                }
            }
        }
        array_paths.sort();
        array_paths.dedup();
    }

    let ref_store: Option<Arc<dyn ReadableListableStorageTraits>> = match reference_dir {
        Some(dir) => Some(Arc::new(FilesystemStore::new(dir).with_context(|| {
            format!("failed to open reference dir {}", dir.display())
        })?)),
        None => None,
    };

    let chunks_decoded = AtomicU64::new(0);
    let mut global_max_abs = 0.0f64;
    let mut global_max_rel = 0.0f64;

    let mut codec_opts = CodecOptions::default();
    codec_opts.set_concurrent_target(1);

    for path in &array_paths {
        let arr = Array::open(zip_store.clone(), path)
            .with_context(|| format!("failed to open array {path} in ZipStore"))?;
        let chunk_grid = arr.chunk_grid();
        let grid_shape = chunk_grid.grid_shape();

        let all_coords = enumerate_coords(grid_shape);

        // Decode all chunks in parallel to verify zero codec corruption.
        all_coords.par_iter().try_for_each(|coords| -> Result<()> {
            let _bytes = arr
                .retrieve_chunk_opt(coords, &codec_opts)
                .with_context(|| format!("failed to decode chunk {coords:?} of {path}"))?;
            chunks_decoded.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;

        // Phase 3: Compare against reference Zarr store if requested.
        if let Some(ref rstore) = ref_store {
            let ref_arr = Array::open(rstore.clone(), path)
                .with_context(|| format!("array {path} missing in reference store"))?;
            if arr.shape() != ref_arr.shape() {
                anyhow::bail!(
                    "shape mismatch for {path}: zip={:?} ref={:?}",
                    arr.shape(),
                    ref_arr.shape()
                );
            }
            if arr.data_type() != ref_arr.data_type() {
                anyhow::bail!(
                    "dtype mismatch for {path}: zip={:?} ref={:?}",
                    arr.data_type(),
                    ref_arr.data_type()
                );
            }

            // Compare chunk-by-chunk using the ZipStore's chunk subsets (works even if rechunked!).
            let stats: Result<(f64, f64)> = all_coords
                .par_iter()
                .try_fold(
                    || (0.0f64, 0.0f64),
                    |(mut mabs, mut mrel), coords| -> Result<(f64, f64)> {
                        let subset = arr.chunk_subset_bounded(coords)?;
                        if subset.num_elements() == 0 {
                            return Ok((mabs, mrel));
                        }
                        match arr.data_type() {
                            DataType::Float32 => {
                                let a: Vec<f32> =
                                    arr.retrieve_array_subset_elements_opt(&subset, &codec_opts)?;
                                let b: Vec<f32> = ref_arr
                                    .retrieve_array_subset_elements_opt(&subset, &codec_opts)?;
                                for (&va, &vb) in a.iter().zip(b.iter()) {
                                    if va.is_nan() != vb.is_nan() {
                                        anyhow::bail!("NaN mismatch in {path}");
                                    }
                                    if va.is_nan() {
                                        continue;
                                    }
                                    let abs = f64::from((va - vb).abs());
                                    if abs > mabs {
                                        mabs = abs;
                                    }
                                    let denom = f64::from(vb.abs());
                                    if denom > 1e-6 {
                                        let rel = abs / denom;
                                        if rel > mrel {
                                            mrel = rel;
                                        }
                                    }
                                }
                            }
                            DataType::Float64 => {
                                let a: Vec<f64> =
                                    arr.retrieve_array_subset_elements_opt(&subset, &codec_opts)?;
                                let b: Vec<f64> = ref_arr
                                    .retrieve_array_subset_elements_opt(&subset, &codec_opts)?;
                                for (&va, &vb) in a.iter().zip(b.iter()) {
                                    if va.is_nan() != vb.is_nan() {
                                        anyhow::bail!("NaN mismatch in {path}");
                                    }
                                    if va.is_nan() {
                                        continue;
                                    }
                                    let abs = (va - vb).abs();
                                    if abs > mabs {
                                        mabs = abs;
                                    }
                                    let denom = vb.abs();
                                    if denom > 1e-12 {
                                        let rel = abs / denom;
                                        if rel > mrel {
                                            mrel = rel;
                                        }
                                    }
                                }
                            }
                            _ => {
                                let a = arr.retrieve_array_subset_opt(&subset, &codec_opts)?;
                                let b = ref_arr.retrieve_array_subset_opt(&subset, &codec_opts)?;
                                if a != b {
                                    anyhow::bail!(
                                        "exact data mismatch in non-float array {path} subset {subset}"
                                    );
                                }
                            }
                        }
                        Ok((mabs, mrel))
                    },
                )
                .try_reduce(
                    || (0.0f64, 0.0f64),
                    |(a1, r1), (a2, r2)| Ok((a1.max(a2), r1.max(r2))),
                );

            let (arr_abs, arr_rel) = stats?;
            global_max_abs = global_max_abs.max(arr_abs);
            global_max_rel = global_max_rel.max(arr_rel);

            if let Some(tol) = max_rel_error_tol {
                if arr_rel > tol {
                    anyhow::bail!(
                        "array {path} max relative error {arr_rel:.3e} exceeds tolerance {tol:.3e}"
                    );
                }
            }
        }
    }

    Ok(VerifySummary {
        zip_entries_checked: total_entries as u64,
        zip_bytes_checked: zip_bytes.load(Ordering::Relaxed),
        arrays_checked: array_paths.len(),
        chunks_decoded: chunks_decoded.load(Ordering::Relaxed),
        max_abs_error: global_max_abs,
        max_rel_error: global_max_rel,
        elapsed_secs: start.elapsed().as_secs_f64(),
    })
}

pub fn enumerate_coords(grid_shape: &[u64]) -> Vec<Vec<u64>> {
    if grid_shape.is_empty() {
        return vec![vec![]];
    }
    let total: usize = grid_shape.iter().map(|&d| d as usize).product();
    let mut out = Vec::with_capacity(total);
    let mut cur = vec![0u64; grid_shape.len()];
    for _ in 0..total {
        out.push(cur.clone());
        for dim in (0..grid_shape.len()).rev() {
            cur[dim] += 1;
            if cur[dim] < grid_shape[dim] {
                break;
            }
            cur[dim] = 0;
        }
    }
    out
}
