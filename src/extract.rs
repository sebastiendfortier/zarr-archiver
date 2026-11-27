//! Parallel extraction of a `.zarr.zip` (`ZipStore`) back to a Zarr directory store.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use zip::ZipArchive;

pub struct UnpackSummary {
    pub files_extracted: u64,
    pub bytes_extracted: u64,
    pub elapsed_secs: f64,
}

fn sanitize_zip_path(name: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("unsafe path in zip archive: {name}");
            }
        }
    }
    Ok(out)
}

pub fn unpack_zip(input_zip: &Path, output_dir: &Path, force: bool) -> Result<UnpackSummary> {
    let start = Instant::now();
    if output_dir.exists() {
        if !force {
            anyhow::bail!(
                "output directory already exists: {} (use --force to overwrite)",
                output_dir.display()
            );
        }
    } else {
        fs::create_dir_all(output_dir)
            .with_context(|| format!("failed to create {}", output_dir.display()))?;
    }

    // Index all entries once, pre-creating all parent directories up front.
    let file =
        File::open(input_zip).with_context(|| format!("failed to open {}", input_zip.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("failed to parse ZIP archive {}", input_zip.display()))?;

    let mut entries: Vec<(usize, PathBuf)> = Vec::with_capacity(archive.len());
    let mut dirs: HashSet<PathBuf> = HashSet::new();

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name().to_string();
        if name.ends_with('/') {
            let rel = sanitize_zip_path(&name)?;
            if !rel.as_os_str().is_empty() {
                dirs.insert(output_dir.join(rel));
            }
            continue;
        }
        let rel = sanitize_zip_path(&name)?;
        let dest = output_dir.join(&rel);
        if let Some(parent) = dest.parent() {
            dirs.insert(parent.to_path_buf());
        }
        entries.push((i, dest));
    }
    drop(archive);

    for d in &dirs {
        fs::create_dir_all(d)
            .with_context(|| format!("failed to create directory {}", d.display()))?;
    }

    // Partition entries across rayon threads; each worker opens its own File/ZipArchive
    // handle for lock-free parallel reads.
    let files_extracted = AtomicU64::new(0);
    let bytes_extracted = AtomicU64::new(0);

    let chunk_size = (entries.len() / rayon::current_num_threads().max(1)).clamp(1, 256);
    entries
        .par_chunks(chunk_size)
        .try_for_each(|batch| -> Result<()> {
            let f = File::open(input_zip)?;
            let mut z = ZipArchive::new(f)?;
            let mut buf = Vec::new();
            for (idx, dest) in batch {
                let mut entry = z.by_index(*idx)?;
                buf.clear();
                buf.reserve(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                fs::write(dest, &buf)
                    .with_context(|| format!("failed to write {}", dest.display()))?;
                files_extracted.fetch_add(1, Ordering::Relaxed);
                bytes_extracted.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
            Ok(())
        })?;

    Ok(UnpackSummary {
        files_extracted: files_extracted.load(Ordering::Relaxed),
        bytes_extracted: bytes_extracted.load(Ordering::Relaxed),
        elapsed_secs: start.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rejects_zip_slip() {
        assert!(sanitize_zip_path("../evil").is_err());
        assert!(sanitize_zip_path("foo/../../bar").is_err());
        assert!(sanitize_zip_path("/etc/passwd").is_err());
        assert_eq!(
            sanitize_zip_path("AirTemp/0.0.0").unwrap(),
            PathBuf::from("AirTemp/0.0.0")
        );
        assert_eq!(
            sanitize_zip_path("./.zmetadata").unwrap(),
            PathBuf::from(".zmetadata")
        );
    }
}
