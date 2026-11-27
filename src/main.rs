mod archive;
mod bitround;
mod extract;
mod verify;
mod zip_store;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use archive::{
    detect_zarr_version, open_input_store, pack_zarr, CodecKind, PackMode, PackOptions,
    ShuffleKind, TargetFormat, ZarrVersion,
};
use extract::unpack_zip;
use verify::verify_zip;

#[derive(Parser)]
#[command(
    name = "zarr-archiver",
    version,
    about = "Fast multi-threaded static CLI for archiving Zarr v2/v3 cubes into standard ZipStores"
)]
struct Cli {
    /// Number of worker threads (default: all logical CPUs)
    #[arg(short = 'j', long, global = true)]
    threads: Option<usize>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Archive a Zarr store (directory or zip) into a single ZIP64 ZipStore
    #[command(alias = "archive")]
    Pack {
        /// Input Zarr directory (or existing .zarr.zip)
        input: PathBuf,
        /// Output .zarr.zip path
        output: PathBuf,
        /// Archiving mode: 'archive' (re-encode for max compression) or 'copy' (fastest lossless repack)
        #[arg(long, value_enum, default_value_t = PackMode::Archive)]
        mode: PackMode,
        /// Target Zarr format (supports v2->v2, v2->v3, v3->v3, v3->v2)
        #[arg(long, value_enum, default_value_t = TargetFormat::Preserve)]
        format: TargetFormat,
        /// Standard built-in Zarr codec (zero external libs needed on read)
        #[arg(long, value_enum, default_value_t = CodecKind::BloscZstd)]
        codec: CodecKind,
        /// Compression level (blosc: 0-9, zstd: 1-22)
        #[arg(long, default_value_t = 6)]
        level: i32,
        /// Blosc shuffle filter ('bit' pairs best with float32 & --keepbits)
        #[arg(long, value_enum, default_value_t = ShuffleKind::Bit)]
        shuffle: ShuffleKind,
        /// IEEE-754 mantissa bitrounding (1..=23) for float data variables (coords & ints stay lossless).
        /// Defaults to 14 (~3.1e-5 max rel err) in archive mode. Pass --lossless to disable.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=23), conflicts_with = "lossless")]
        keepbits: Option<u8>,
        /// Disable mantissa bitrounding (100% bit-exact lossless re-encoding)
        #[arg(long, conflicts_with = "keepbits")]
        lossless: bool,
        /// Optional target uncompressed chunk size in MiB for chunk coalescing (e.g. 16 or 32)
        #[arg(long)]
        rechunk_mb: Option<u64>,
        /// Overwrite output file if it already exists
        #[arg(short, long)]
        force: bool,
        /// Suppress per-array progress lines
        #[arg(short, long)]
        quiet: bool,
    },

    /// Extract a .zarr.zip ZipStore back to a directory in parallel
    #[command(alias = "extract")]
    Unpack {
        /// Input .zarr.zip file
        input: PathBuf,
        /// Destination directory
        output: PathBuf,
        /// Overwrite existing directory contents
        #[arg(short, long)]
        force: bool,
    },

    /// Verify ZIP64 CRC32 integrity, decode all Zarr chunks, and optionally compare against reference
    Verify {
        /// Path to .zarr.zip archive
        input: PathBuf,
        /// Optional reference Zarr directory to compare array values against
        #[arg(long)]
        reference: Option<PathBuf>,
        /// Fail if max relative error against reference exceeds this threshold
        #[arg(long)]
        max_rel_error: Option<f64>,
    },

    /// Inspect a Zarr directory or .zarr.zip hierarchy
    Info {
        /// Path to Zarr directory or .zarr.zip
        input: PathBuf,
    },
}

fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = b as f64;
    let mut unit = 0;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{b} B")
    } else {
        format!("{val:.2} {}", UNITS[unit])
    }
}

fn fmt_ver(v: ZarrVersion) -> &'static str {
    match v {
        ZarrVersion::V2 => "v2",
        ZarrVersion::V3 => "v3",
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(n) = cli.threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(n.max(1))
            .build_global()?;
    }

    match cli.command {
        Commands::Pack {
            input,
            output,
            mode,
            format,
            codec,
            level,
            shuffle,
            keepbits,
            lossless,
            rechunk_mb,
            force,
            quiet,
        } => {
            let effective_keepbits = match (mode, lossless, keepbits) {
                (PackMode::Copy, _, kb) => kb, // archive.rs rejects Some(_) in copy mode
                (PackMode::Archive, true, _) => None,
                (PackMode::Archive, false, Some(kb)) => Some(kb),
                (PackMode::Archive, false, None) => Some(14),
            };
            let opts = PackOptions {
                mode,
                format,
                codec,
                level,
                shuffle,
                keepbits: effective_keepbits,
                rechunk_mb,
                force,
                quiet,
            };
            let s = pack_zarr(&input, &output, &opts)?;
            let ratio = if s.output_bytes > 0 {
                s.input_bytes as f64 / s.output_bytes as f64
            } else {
                0.0
            };
            let throughput_mb_s = if s.elapsed_secs > 0.0 {
                (s.input_bytes as f64 / (1024.0 * 1024.0)) / s.elapsed_secs
            } else {
                0.0
            };
            println!(
                "Packed {} -> {} ({} -> {}, entries={}, arrays={})",
                input.display(),
                output.display(),
                fmt_ver(s.input_version),
                fmt_ver(s.output_version),
                s.entries_written,
                s.arrays_processed,
            );
            println!(
                "Size: {} -> {} ({ratio:.2}x) in {:.2}s ({throughput_mb_s:.1} MiB/s input)",
                fmt_bytes(s.input_bytes),
                fmt_bytes(s.output_bytes),
                s.elapsed_secs,
            );
        }

        Commands::Unpack {
            input,
            output,
            force,
        } => {
            let s = unpack_zip(&input, &output, force)?;
            let throughput = if s.elapsed_secs > 0.0 {
                (s.bytes_extracted as f64 / (1024.0 * 1024.0)) / s.elapsed_secs
            } else {
                0.0
            };
            println!(
                "Unpacked {} -> {} ({} files, {}) in {:.2}s ({throughput:.1} MiB/s)",
                input.display(),
                output.display(),
                s.files_extracted,
                fmt_bytes(s.bytes_extracted),
                s.elapsed_secs,
            );
        }

        Commands::Verify {
            input,
            reference,
            max_rel_error,
        } => {
            let s = verify_zip(&input, reference.as_deref(), max_rel_error)?;
            println!(
                "Verified {} in {:.2}s: {} zip entries ({}), {} arrays, {} chunks decoded OK",
                input.display(),
                s.elapsed_secs,
                s.zip_entries_checked,
                fmt_bytes(s.zip_bytes_checked),
                s.arrays_checked,
                s.chunks_decoded,
            );
            if reference.is_some() {
                println!(
                    "Reference comparison: max_abs_error={:.3e}, max_rel_error={:.3e}",
                    s.max_abs_error, s.max_rel_error,
                );
            }
        }

        Commands::Info { input } => {
            let store = open_input_store(&input)?;
            let ver = detect_zarr_version(&store)?;
            let root = zarrs::node::Node::open(&store, "/")?;
            println!("Path: {}", input.display());
            println!("Zarr format: {}", fmt_ver(ver));
            println!("{}", root.hierarchy_tree());
        }
    }

    Ok(())
}
