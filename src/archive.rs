//! Core Zarr -> ZipStore archiving engine.
//!
//! Supports:
//! - Fast lossless copy mode (parallel file reads + SIMD CRC32 + ZIP64 `ZIP_STORED`)
//! - Full re-encoding / format conversion (`v2->v2`, `v2->v3`, `v3->v3`, `v3->v2`)
//! - Standard zero-external-dep codecs (`blosc+zstd`, `zstd`, `blosc+lz4`, `none`)
//! - Optional IEEE-754 mantissa bitrounding (`--keepbits`) for float data variables
//! - Optional chunk coalescing (`--rechunk`) for higher archive compression ratios

use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::ValueEnum;
use rayon::prelude::*;
use serde_json::{json, Map, Value};
use walkdir::WalkDir;
use zarrs::array::chunk_key_encoding::DefaultChunkKeyEncoding;
use zarrs::array::codec::bytes_to_bytes::blosc::{
    BloscCodec, BloscCompressionLevel, BloscCompressor, BloscShuffleMode,
};
use zarrs::array::codec::bytes_to_bytes::zstd::ZstdCodec;
use zarrs::array::codec::{BytesCodec, BytesToBytesCodecTraits, CodecOptions};
use zarrs::array::{
    Array, ArrayBuilder, ArrayBytes, ArrayMetadata, ArrayMetadataOptions, ChunkKeyEncoding,
    DataType, DimensionName, FillValue,
};
use zarrs::group::{Group, GroupBuilder, GroupMetadata};
use zarrs::metadata::v2::{
    ArrayMetadataV2, ArrayMetadataV2Order, DataTypeMetadataV2, FillValueMetadataV2,
    GroupMetadataV2, MetadataV2,
};
use zarrs::metadata::{ChunkKeySeparator, ChunkShape, Endianness};
use zarrs::node::{Node, NodeMetadata};
use zarrs_filesystem::FilesystemStore;
use zarrs_storage::ReadableListableStorageTraits;
use zarrs_zip::ZipStorageAdapter;

use crate::bitround::{bitround_f32_le_bytes, bitround_f64_le_bytes};
use crate::verify::enumerate_coords;
use crate::zip_store::ZipWriterStore;

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum PackMode {
    /// Re-encode chunks with high-compression standard codecs (and optional bitround/rechunk/format conversion)
    Archive,
    /// Lossless fast copy of raw Zarr files directly into a ZIP64 ZipStore (no decoding/re-encoding)
    Copy,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum TargetFormat {
    Preserve,
    V2,
    V3,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum CodecKind {
    BloscZstd,
    Zstd,
    BloscLz4,
    None,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum ShuffleKind {
    Bit,
    Byte,
    None,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ZarrVersion {
    V2,
    V3,
}

pub struct PackOptions {
    pub mode: PackMode,
    pub format: TargetFormat,
    pub codec: CodecKind,
    pub level: i32,
    pub shuffle: ShuffleKind,
    pub keepbits: Option<u8>,
    pub rechunk_mb: Option<u64>,
    pub force: bool,
    pub quiet: bool,
}

pub struct PackSummary {
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub entries_written: u64,
    pub arrays_processed: usize,
    pub input_version: ZarrVersion,
    pub output_version: ZarrVersion,
    pub elapsed_secs: f64,
}

/// Heuristic for coordinate arrays that should always remain lossless.
fn is_coordinate_array(name: &str, ndim: usize) -> bool {
    if ndim <= 1 {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "lat"
            | "lon"
            | "latitude"
            | "longitude"
            | "rlat"
            | "rlon"
            | "x"
            | "y"
            | "z"
            | "time"
            | "valid_time"
            | "step"
            | "forecast_reference_time"
            | "level"
            | "isobaricinhpa"
            | "heightaboveground"
            | "surface"
            | "crs"
            | "spatial_ref"
            | "rotated_pole"
    )
}

/// Measure total bytes on disk for a directory or single file.
pub fn path_size_bytes(path: &Path) -> u64 {
    if path.is_file() {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    WalkDir::new(path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Open either a directory Zarr store or a `.zip` Zarr store as a unified readable/listable store.
pub fn open_input_store(input: &Path) -> Result<Arc<dyn ReadableListableStorageTraits>> {
    if input.is_file() {
        let parent = input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = input
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid input zip path: {}", input.display()))?;
        let fs_store = Arc::new(FilesystemStore::new(parent)?);
        let key = zarrs_storage::StoreKey::new(file_name.to_string_lossy().as_ref())?;
        let zip_store = ZipStorageAdapter::new(fs_store, key)
            .with_context(|| format!("failed to open input ZipStore {}", input.display()))?;
        Ok(Arc::new(zip_store))
    } else {
        let fs_store = FilesystemStore::new(input)
            .with_context(|| format!("failed to open input Zarr store {}", input.display()))?;
        Ok(Arc::new(fs_store))
    }
}

pub fn detect_zarr_version(store: &Arc<dyn ReadableListableStorageTraits>) -> Result<ZarrVersion> {
    let k_v3 = zarrs_storage::StoreKey::new("zarr.json")?;
    if store.get(&k_v3)?.is_some() {
        return Ok(ZarrVersion::V3);
    }
    let k_v2_g = zarrs_storage::StoreKey::new(".zgroup")?;
    let k_v2_a = zarrs_storage::StoreKey::new(".zarray")?;
    if store.get(&k_v2_g)?.is_some() || store.get(&k_v2_a)?.is_some() {
        return Ok(ZarrVersion::V2);
    }
    anyhow::bail!("input does not look like a Zarr v2 or v3 store (no zarr.json, .zgroup, or .zarray at root)")
}

pub fn pack_zarr(input: &Path, output: &Path, opts: &PackOptions) -> Result<PackSummary> {
    let start = Instant::now();
    if !input.exists() {
        anyhow::bail!("input path does not exist: {}", input.display());
    }

    let input_bytes = path_size_bytes(input);

    // Fast lossless copy path when requested on a directory store.
    if opts.mode == PackMode::Copy {
        if !input.is_dir() {
            anyhow::bail!("--mode copy requires a Zarr directory as input");
        }
        if opts.format != TargetFormat::Preserve
            || opts.keepbits.is_some()
            || opts.rechunk_mb.is_some()
        {
            anyhow::bail!(
                "--mode copy cannot be combined with --format v2/v3, --keepbits, or --rechunk (use --mode archive)"
            );
        }
        let store = open_input_store(input)?;
        let version = detect_zarr_version(&store)?;
        drop(store);
        return pack_fast_copy(input, output, opts.force, input_bytes, version, start);
    }

    // Re-encode / convert / rechunk mode.
    let src_store = open_input_store(input)?;
    let input_version = detect_zarr_version(&src_store)?;
    let output_version = match opts.format {
        TargetFormat::Preserve => input_version,
        TargetFormat::V2 => ZarrVersion::V2,
        TargetFormat::V3 => ZarrVersion::V3,
    };

    let zip_store = Arc::new(ZipWriterStore::create(output, opts.force)?);
    let root = Node::open(&src_store, "/")
        .with_context(|| format!("failed to open Zarr hierarchy at {}", input.display()))?;

    let mut v2_consolidated: BTreeMap<String, Value> = BTreeMap::new();
    let mut arrays_processed = 0usize;

    process_node(
        &root,
        &src_store,
        &zip_store,
        output_version,
        opts,
        &mut v2_consolidated,
        &mut arrays_processed,
    )?;

    // Write consolidated `.zmetadata` for Zarr V2 so xarray/zarr opens instantaneously.
    if output_version == ZarrVersion::V2 && !v2_consolidated.is_empty() {
        let consolidated = json!({
            "zarr_consolidated_format": 1,
            "metadata": v2_consolidated,
        });
        let bytes = serde_json::to_vec_pretty(&consolidated)?;
        zip_store.write_entry(".zmetadata", &bytes)?;
    }

    let entries_written = zip_store.entry_count();
    let output_bytes = zip_store.finish()?;

    Ok(PackSummary {
        input_bytes,
        output_bytes,
        entries_written,
        arrays_processed,
        input_version,
        output_version,
        elapsed_secs: start.elapsed().as_secs_f64(),
    })
}

fn is_metadata_filename(name: &str) -> bool {
    matches!(
        name,
        ".zmetadata" | ".zgroup" | ".zarray" | ".zattrs" | "zarr.json"
    )
}

fn pack_fast_copy(
    input_dir: &Path,
    output: &Path,
    force: bool,
    input_bytes: u64,
    version: ZarrVersion,
    start: Instant,
) -> Result<PackSummary> {
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    for entry in WalkDir::new(input_dir).into_iter() {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let abs = entry.path().to_path_buf();
        let rel = abs
            .strip_prefix(input_dir)
            .with_context(|| format!("strip_prefix failed for {}", abs.display()))?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        files.push((abs, rel_str));
    }

    // Place metadata entries first, then chunk files sorted by path for clean locality.
    files.sort_by(|a, b| {
        let a_name = a.1.rsplit('/').next().unwrap_or(&a.1);
        let b_name = b.1.rsplit('/').next().unwrap_or(&b.1);
        let a_meta = is_metadata_filename(a_name);
        let b_meta = is_metadata_filename(b_name);
        b_meta.cmp(&a_meta).then_with(|| a.1.cmp(&b.1))
    });

    let zip_store = ZipWriterStore::create(output, force)?;

    // Read in parallel in bounded batches (keep peak RAM modest even on 100 GiB cubes).
    const BATCH_FILES: usize = 256;
    for batch in files.chunks(BATCH_FILES) {
        let loaded: Vec<(String, Vec<u8>)> = batch
            .par_iter()
            .map(|(abs, rel)| -> Result<(String, Vec<u8>)> {
                let data =
                    fs::read(abs).with_context(|| format!("failed to read {}", abs.display()))?;
                Ok((rel.clone(), data))
            })
            .collect::<Result<Vec<_>>>()?;

        for (rel, data) in loaded {
            zip_store.write_entry(&rel, &data)?;
        }
    }

    let entries_written = zip_store.entry_count();
    let output_bytes = zip_store.finish()?;

    Ok(PackSummary {
        input_bytes,
        output_bytes,
        entries_written,
        arrays_processed: 0,
        input_version: version,
        output_version: version,
        elapsed_secs: start.elapsed().as_secs_f64(),
    })
}

fn process_node(
    node: &Node,
    src_store: &Arc<dyn ReadableListableStorageTraits>,
    dst_store: &Arc<ZipWriterStore>,
    output_version: ZarrVersion,
    opts: &PackOptions,
    v2_consolidated: &mut BTreeMap<String, Value>,
    arrays_processed: &mut usize,
) -> Result<()> {
    let path_str = node.path().as_str();
    match node.metadata() {
        NodeMetadata::Group(group_meta) => {
            let attrs = match group_meta {
                GroupMetadata::V2(m) => m.attributes.clone(),
                GroupMetadata::V3(m) => m.attributes.clone(),
            };
            write_group(dst_store, path_str, attrs, output_version, v2_consolidated)?;
            for child in node.children() {
                process_node(
                    child,
                    src_store,
                    dst_store,
                    output_version,
                    opts,
                    v2_consolidated,
                    arrays_processed,
                )?;
            }
        }
        NodeMetadata::Array(_) => {
            process_array(
                src_store,
                dst_store,
                path_str,
                output_version,
                opts,
                v2_consolidated,
            )?;
            *arrays_processed += 1;
        }
    }
    Ok(())
}

fn join_rel(node_path: &str, leaf: &str) -> String {
    let trimmed = node_path.trim_start_matches('/');
    if trimmed.is_empty() {
        leaf.to_string()
    } else {
        format!("{trimmed}/{leaf}")
    }
}

fn write_group(
    dst_store: &Arc<ZipWriterStore>,
    path_str: &str,
    attrs: Map<String, Value>,
    output_version: ZarrVersion,
    v2_consolidated: &mut BTreeMap<String, Value>,
) -> Result<()> {
    match output_version {
        ZarrVersion::V3 => {
            let mut builder = GroupBuilder::new();
            builder.attributes(attrs);
            let group = builder.build(dst_store.clone(), path_str)?;
            group.store_metadata()?;
        }
        ZarrVersion::V2 => {
            let meta = GroupMetadataV2::new().with_attributes(attrs.clone());
            let group =
                Group::new_with_metadata(dst_store.clone(), path_str, GroupMetadata::V2(meta))?;
            group.store_metadata()?;

            v2_consolidated.insert(join_rel(path_str, ".zgroup"), json!({ "zarr_format": 2 }));
            if !attrs.is_empty() {
                v2_consolidated.insert(join_rel(path_str, ".zattrs"), Value::Object(attrs));
            }
        }
    }
    Ok(())
}

fn compute_target_chunk_shape(
    array_shape: &[u64],
    orig_chunk_shape: &[u64],
    elem_bytes: usize,
    rechunk_mb: Option<u64>,
) -> Vec<u64> {
    if array_shape.is_empty() {
        return orig_chunk_shape.to_vec();
    }
    let Some(target_mb) = rechunk_mb else {
        return orig_chunk_shape.to_vec();
    };
    // 1D arrays (coordinates) -> single chunk
    if array_shape.len() == 1 {
        return vec![array_shape[0].max(1)];
    }

    let target_bytes = target_mb.saturating_mul(1024 * 1024).max(65536);
    let mut chunks = orig_chunk_shape.to_vec();

    let chunk_bytes = |c: &[u64]| -> u128 {
        let elems: u128 = c.iter().map(|&x| u128::from(x.max(1))).product();
        elems * (elem_bytes.max(1) as u128)
    };

    // Greedily double trailing (spatial) dimensions first, then earlier dimensions,
    // clamping to array_shape, until we approach target_bytes.
    loop {
        let cur = chunk_bytes(&chunks);
        if cur >= u128::from(target_bytes) {
            break;
        }
        let mut grew = false;
        for dim in (0..chunks.len()).rev() {
            if chunks[dim] < array_shape[dim] {
                let next = (chunks[dim].saturating_mul(2)).min(array_shape[dim]);
                let mut candidate = chunks.clone();
                candidate[dim] = next;
                if chunk_bytes(&candidate) <= u128::from(target_bytes) * 3 / 2
                    || cur < u128::from(target_bytes) / 2
                {
                    chunks[dim] = next;
                    grew = true;
                    if chunk_bytes(&chunks) >= u128::from(target_bytes) {
                        break;
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }

    chunks
}

fn build_v3_bytes_to_bytes_codecs(
    opts: &PackOptions,
    typesize: usize,
) -> Result<Vec<Arc<dyn BytesToBytesCodecTraits>>> {
    let shuffle = match opts.shuffle {
        ShuffleKind::Bit => BloscShuffleMode::BitShuffle,
        ShuffleKind::Byte => BloscShuffleMode::Shuffle,
        ShuffleKind::None => BloscShuffleMode::NoShuffle,
    };
    let ts = if shuffle == BloscShuffleMode::NoShuffle {
        None
    } else {
        Some(typesize.max(1))
    };

    let codecs: Vec<Arc<dyn BytesToBytesCodecTraits>> = match opts.codec {
        CodecKind::BloscZstd => {
            let clevel = BloscCompressionLevel::try_from(opts.level.clamp(0, 9) as u8)
                .map_err(|v| anyhow::anyhow!("invalid blosc compression level: {v}"))?;
            vec![Arc::new(BloscCodec::new(
                BloscCompressor::Zstd,
                clevel,
                None,
                shuffle,
                ts,
            )?)]
        }
        CodecKind::BloscLz4 => {
            let clevel = BloscCompressionLevel::try_from(opts.level.clamp(0, 9) as u8)
                .map_err(|v| anyhow::anyhow!("invalid blosc compression level: {v}"))?;
            vec![Arc::new(BloscCodec::new(
                BloscCompressor::LZ4,
                clevel,
                None,
                shuffle,
                ts,
            )?)]
        }
        CodecKind::Zstd => {
            let clevel = opts.level.clamp(1, 22);
            vec![Arc::new(ZstdCodec::new(clevel, false))]
        }
        CodecKind::None => vec![],
    };
    Ok(codecs)
}

fn build_v2_compressor_metadata(opts: &PackOptions) -> Result<Option<MetadataV2>> {
    let shuffle_int: i64 = match opts.shuffle {
        ShuffleKind::None => 0,
        ShuffleKind::Byte => 1,
        ShuffleKind::Bit => 2,
    };
    let val = match opts.codec {
        CodecKind::BloscZstd => Some(json!({
            "id": "blosc",
            "cname": "zstd",
            "clevel": opts.level.clamp(0, 9),
            "shuffle": shuffle_int,
            "blocksize": 0
        })),
        CodecKind::BloscLz4 => Some(json!({
            "id": "blosc",
            "cname": "lz4",
            "clevel": opts.level.clamp(0, 9),
            "shuffle": shuffle_int,
            "blocksize": 0
        })),
        CodecKind::Zstd => Some(json!({
            "id": "zstd",
            "level": opts.level.clamp(1, 22)
        })),
        CodecKind::None => None,
    };
    match val {
        Some(v) => Ok(Some(serde_json::from_value(v)?)),
        None => Ok(None),
    }
}

fn data_type_to_v2(dt: &DataType) -> Result<DataTypeMetadataV2> {
    let s = match dt {
        DataType::Bool => "|b1",
        DataType::Int8 => "|i1",
        DataType::Int16 => "<i2",
        DataType::Int32 => "<i4",
        DataType::Int64 => "<i8",
        DataType::UInt8 => "|u1",
        DataType::UInt16 => "<u2",
        DataType::UInt32 => "<u4",
        DataType::UInt64 => "<u8",
        DataType::Float16 => "<f2",
        DataType::Float32 => "<f4",
        DataType::Float64 => "<f8",
        DataType::Complex64 => "<c8",
        DataType::Complex128 => "<c16",
        other => anyhow::bail!("data type {other:?} is not supported for Zarr V2 output"),
    };
    Ok(DataTypeMetadataV2::Simple(s.to_string()))
}

fn fill_value_to_v2(dt: &DataType, fv: &FillValue) -> Result<FillValueMetadataV2> {
    let bytes = fv.as_ne_bytes();
    let v2 = match dt {
        DataType::Bool => FillValueMetadataV2::Number(serde_json::Number::from(u8::from(
            bytes.first().copied().unwrap_or(0) != 0,
        ))),
        DataType::Int8 => FillValueMetadataV2::Number(serde_json::Number::from(bytes[0] as i8)),
        DataType::Int16 => FillValueMetadataV2::Number(serde_json::Number::from(
            i16::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::Int32 => FillValueMetadataV2::Number(serde_json::Number::from(
            i32::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::Int64 => FillValueMetadataV2::Number(serde_json::Number::from(
            i64::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::UInt8 => FillValueMetadataV2::Number(serde_json::Number::from(bytes[0])),
        DataType::UInt16 => FillValueMetadataV2::Number(serde_json::Number::from(
            u16::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::UInt32 => FillValueMetadataV2::Number(serde_json::Number::from(
            u32::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::UInt64 => FillValueMetadataV2::Number(serde_json::Number::from(
            u64::from_ne_bytes(bytes.try_into()?),
        )),
        DataType::Float32 => {
            let v = f32::from_ne_bytes(bytes.try_into()?);
            if v.is_nan() {
                FillValueMetadataV2::NaN
            } else if v.is_infinite() {
                if v.is_sign_positive() {
                    FillValueMetadataV2::Infinity
                } else {
                    FillValueMetadataV2::NegInfinity
                }
            } else {
                FillValueMetadataV2::Number(
                    serde_json::Number::from_f64(f64::from(v))
                        .ok_or_else(|| anyhow::anyhow!("non-finite f32 fill value"))?,
                )
            }
        }
        DataType::Float64 => {
            let v = f64::from_ne_bytes(bytes.try_into()?);
            if v.is_nan() {
                FillValueMetadataV2::NaN
            } else if v.is_infinite() {
                if v.is_sign_positive() {
                    FillValueMetadataV2::Infinity
                } else {
                    FillValueMetadataV2::NegInfinity
                }
            } else {
                FillValueMetadataV2::Number(
                    serde_json::Number::from_f64(v)
                        .ok_or_else(|| anyhow::anyhow!("non-finite f64 fill value"))?,
                )
            }
        }
        _ => FillValueMetadataV2::Null,
    };
    Ok(v2)
}

fn process_array(
    src_store: &Arc<dyn ReadableListableStorageTraits>,
    dst_store: &Arc<ZipWriterStore>,
    path_str: &str,
    output_version: ZarrVersion,
    opts: &PackOptions,
    v2_consolidated: &mut BTreeMap<String, Value>,
) -> Result<()> {
    let src_arr = Array::open(src_store.clone(), path_str)
        .with_context(|| format!("failed to open source array {path_str}"))?;

    let shape = src_arr.shape().to_vec();
    let dtype = src_arr.data_type().clone();
    let elem_bytes = dtype.fixed_size().unwrap_or(1);
    let fill_value = src_arr.fill_value().clone();

    let orig_chunk_shape: Vec<u64> = if shape.is_empty() {
        vec![]
    } else {
        let zero_coords = vec![0u64; shape.len()];
        src_arr
            .chunk_shape(&zero_coords)?
            .iter()
            .map(|n| n.get())
            .collect()
    };

    let target_chunks =
        compute_target_chunk_shape(&shape, &orig_chunk_shape, elem_bytes, opts.rechunk_mb);
    let rechunked = target_chunks != orig_chunk_shape;

    let array_name = path_str.rsplit('/').next().unwrap_or(path_str);
    let apply_keepbits = opts.keepbits.filter(|_| {
        matches!(dtype, DataType::Float32 | DataType::Float64)
            && !is_coordinate_array(array_name, shape.len())
    });

    // Preserve xarray dimension names cleanly across v2 <-> v3 conversions.
    let mut attrs = src_arr.attributes().clone();
    let dim_names: Option<Vec<Option<String>>> = src_arr
        .dimension_names()
        .as_ref()
        .map(|dns| {
            dns.iter()
                .map(|d| d.as_deref().map(str::to_string))
                .collect()
        })
        .or_else(|| {
            attrs
                .get("_ARRAY_DIMENSIONS")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().map(|x| x.as_str().map(str::to_string)).collect())
        });

    let dst_arr: Array<ZipWriterStore> = match output_version {
        ZarrVersion::V3 => {
            // In Zarr V3, dimension names live in `dimension_names` (xarray prefers removing duplicate _ARRAY_DIMENSIONS).
            attrs.remove("_ARRAY_DIMENSIONS");
            let mut builder = ArrayBuilder::new(
                shape.clone(),
                target_chunks.clone(),
                dtype.clone(),
                fill_value.clone(),
            );
            builder.attributes(attrs);
            if let Some(ref dns) = dim_names {
                let dn_strs: Vec<DimensionName> =
                    dns.iter().map(|d| DimensionName::from(d.clone())).collect();
                builder.dimension_names(Some(dn_strs));
            }
            builder.array_to_bytes_codec(Arc::new(BytesCodec::new(Some(Endianness::Little))));
            let b2b = build_v3_bytes_to_bytes_codecs(opts, elem_bytes)?;
            builder.bytes_to_bytes_codecs(b2b);
            builder.chunk_key_encoding(ChunkKeyEncoding::new(DefaultChunkKeyEncoding::default()));
            let arr = builder.build(dst_store.clone(), path_str)?;
            arr.store_metadata_opt(&ArrayMetadataOptions::default())?;
            arr
        }
        ZarrVersion::V2 => {
            // In Zarr V2, xarray requires `_ARRAY_DIMENSIONS` in `.zattrs`.
            if !attrs.contains_key("_ARRAY_DIMENSIONS") {
                if let Some(ref dns) = dim_names {
                    if dns.iter().all(|d| d.is_some()) {
                        let list: Vec<Value> = dns
                            .iter()
                            .map(|d| Value::String(d.clone().unwrap()))
                            .collect();
                        attrs.insert("_ARRAY_DIMENSIONS".to_string(), Value::Array(list));
                    }
                }
            }

            let chunk_shape_nz: ChunkShape = target_chunks
                .iter()
                .map(|&c| NonZeroU64::new(c.max(1)).unwrap())
                .collect::<Vec<_>>()
                .into();
            let v2_dtype = data_type_to_v2(&dtype)?;
            let v2_fill = fill_value_to_v2(&dtype, &fill_value)?;
            let v2_comp = build_v2_compressor_metadata(opts)?;

            let mut meta_v2 = ArrayMetadataV2::new(
                shape.clone(),
                chunk_shape_nz,
                v2_dtype,
                v2_fill,
                v2_comp,
                None,
            );
            meta_v2.order = ArrayMetadataV2Order::C;
            meta_v2.dimension_separator = ChunkKeySeparator::Dot;
            meta_v2.attributes = attrs.clone();

            // Record for `.zmetadata` before writing.
            let mut zarray_only = meta_v2.clone();
            zarray_only.attributes = Map::new();
            let mut zarray_val = serde_json::to_value(&zarray_only)?;
            if let Some(obj) = zarray_val.as_object_mut() {
                obj.remove("node_type");
            }
            v2_consolidated.insert(join_rel(path_str, ".zarray"), zarray_val);
            if !attrs.is_empty() {
                v2_consolidated.insert(join_rel(path_str, ".zattrs"), Value::Object(attrs));
            }

            let arr =
                Array::new_with_metadata(dst_store.clone(), path_str, ArrayMetadata::V2(meta_v2))?;
            arr.store_metadata()?;
            arr
        }
    };

    // Enumerate output chunks and process in parallel with bounded memory batches.
    let grid_shape = dst_arr.chunk_grid().grid_shape();
    let all_coords = enumerate_coords(grid_shape);

    let mut codec_opts = CodecOptions::default();
    codec_opts.set_concurrent_target(1);
    let batch_size = (rayon::current_num_threads().max(1) * 2).min(128);
    let done_chunks = AtomicU64::new(0);

    for batch in all_coords.chunks(batch_size) {
        batch.par_iter().try_for_each(|coords| -> Result<()> {
            let chunk_bytes: ArrayBytes<'_> = if !rechunked {
                src_arr
                    .retrieve_chunk_opt(coords, &codec_opts)
                    .with_context(|| format!("failed reading chunk {coords:?} of {path_str}"))?
            } else {
                let bounded = dst_arr.chunk_subset_bounded(coords)?;
                let full_shape: Vec<u64> = dst_arr
                    .chunk_shape(coords)?
                    .iter()
                    .map(|n| n.get())
                    .collect();
                let data = src_arr
                    .retrieve_array_subset_opt(&bounded, &codec_opts)
                    .with_context(|| format!("failed reading subset {bounded} of {path_str}"))?;
                if bounded.shape() == full_shape.as_slice() {
                    data
                } else {
                    pad_edge_chunk(&data, bounded.shape(), &full_shape, elem_bytes, &fill_value)?
                }
            };

            let final_bytes = match (apply_keepbits, chunk_bytes) {
                (Some(kb), ArrayBytes::Fixed(cow)) => {
                    let mut owned = cow.into_owned();
                    match dtype {
                        DataType::Float32 => bitround_f32_le_bytes(&mut owned, kb),
                        DataType::Float64 => bitround_f64_le_bytes(&mut owned, kb),
                        _ => {}
                    }
                    ArrayBytes::from(owned)
                }
                (_, other) => other,
            };

            dst_arr
                .store_chunk_opt(coords, final_bytes, &codec_opts)
                .with_context(|| format!("failed writing chunk {coords:?} of {path_str}"))?;
            done_chunks.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
    }

    if !opts.quiet {
        let kb_note = match apply_keepbits {
            Some(kb) => format!(" [bitround={kb}]"),
            None => String::new(),
        };
        eprintln!(
            "  {path_str}: shape={shape:?} chunks={target_chunks:?} ({} chunks){kb_note}",
            done_chunks.load(Ordering::Relaxed)
        );
    }

    Ok(())
}

/// Pad a partial edge chunk (`sub_shape`) into a full `full_shape` C-order buffer filled with `fill_value`.
fn pad_edge_chunk<'a>(
    src: &ArrayBytes<'_>,
    sub_shape: &[u64],
    full_shape: &[u64],
    elem_bytes: usize,
    fill_value: &FillValue,
) -> Result<ArrayBytes<'a>> {
    let ArrayBytes::Fixed(src_bytes) = src else {
        anyhow::bail!("rechunking variable-length dtypes on partial edge chunks is not supported");
    };
    let total_elems: usize = full_shape.iter().map(|&d| d as usize).product();
    let mut dst = vec![0u8; total_elems * elem_bytes];

    // Fill with fill_value pattern.
    let fv = fill_value.as_ne_bytes();
    if fv.len() == elem_bytes && !fv.is_empty() {
        for slot in dst.chunks_exact_mut(elem_bytes) {
            slot.copy_from_slice(fv);
        }
    }

    // Copy contiguous rows along the last dimension.
    let ndim = full_shape.len();
    if ndim == 0 {
        dst.copy_from_slice(src_bytes);
        return Ok(ArrayBytes::from(dst));
    }

    let row_elems = sub_shape[ndim - 1] as usize;
    let row_bytes = row_elems * elem_bytes;
    let num_rows: usize = sub_shape[..ndim - 1].iter().map(|&d| d as usize).product();

    let mut dst_strides = vec![1usize; ndim];
    for d in (0..ndim - 1).rev() {
        dst_strides[d] = dst_strides[d + 1] * (full_shape[d + 1] as usize);
    }

    let mut idx = vec![0usize; ndim - 1];
    for r in 0..num_rows {
        let mut dst_elem_offset = 0usize;
        for d in 0..(ndim - 1) {
            dst_elem_offset += idx[d] * dst_strides[d];
        }
        let src_off = r * row_bytes;
        let dst_off = dst_elem_offset * elem_bytes;
        dst[dst_off..dst_off + row_bytes].copy_from_slice(&src_bytes[src_off..src_off + row_bytes]);

        for d in (0..(ndim - 1)).rev() {
            idx[d] += 1;
            if idx[d] < sub_shape[d] as usize {
                break;
            }
            idx[d] = 0;
        }
    }

    Ok(ArrayBytes::from(dst))
}
