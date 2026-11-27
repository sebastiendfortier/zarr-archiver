//! Thread-safe ZIP64 `ZipStore` writer using `ZIP_STORED` (method 0) for fast random access.
//!
//! Implements `zarrs_storage::WritableStorageTraits` so `zarrs` arrays and groups can write
//! metadata and chunks directly into a `.zarr.zip` archive via an atomic temp file.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result};
use zarrs_storage::{Bytes, StorageError, StoreKey, WritableStorageTraits};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const BUF_CAPACITY: usize = 4 * 1024 * 1024; // 4 MiB sequential write buffer

struct InnerWriter {
    writer: Option<ZipWriter<BufWriter<File>>>,
    written_keys: HashSet<String>,
}

/// A thread-safe, streaming ZIP64 `ZipStore` writer.
///
/// Writes to `<output>.tmp` and atomically renames to `<output>` on [`ZipWriterStore::finish`].
pub struct ZipWriterStore {
    final_path: PathBuf,
    tmp_path: PathBuf,
    inner: Mutex<InnerWriter>,
    entry_count: AtomicU64,
    bytes_written: AtomicU64,
}

impl ZipWriterStore {
    pub fn create(output_path: &Path, force: bool) -> Result<Self> {
        if output_path.exists() && !force {
            anyhow::bail!(
                "output file already exists: {} (use --force to overwrite)",
                output_path.display()
            );
        }
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create directory {}", parent.display()))?;
            }
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            output_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive"),
            std::process::id()
        );
        let tmp_path = output_path.with_file_name(tmp_name);
        let file = File::create(&tmp_path)
            .with_context(|| format!("failed to create temp archive {}", tmp_path.display()))?;
        let buf = BufWriter::with_capacity(BUF_CAPACITY, file);
        let writer = ZipWriter::new(buf);

        Ok(Self {
            final_path: output_path.to_path_buf(),
            tmp_path,
            inner: Mutex::new(InnerWriter {
                writer: Some(writer),
                written_keys: HashSet::new(),
            }),
            entry_count: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
        })
    }

    /// Write a single entry into the ZIP64 archive using `ZIP_STORED`.
    pub fn write_entry(&self, name: &str, data: &[u8]) -> Result<()> {
        let key = name.trim_start_matches('/');
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("zip writer mutex poisoned"))?;
        if !guard.written_keys.insert(key.to_string()) {
            // Avoid duplicate ZIP entries for the same key.
            return Ok(());
        }
        if guard.writer.is_none() {
            anyhow::bail!("zip writer already finalized");
        }

        // Emit explicit parent directory entries (e.g. "AirTemp/") so `zarrs_zip`
        // `list_dir` and tools expecting ZIP directory records discover all groups/arrays.
        if let Some(last_slash) = key.rfind('/') {
            let mut pos = 0;
            while let Some(rel_slash) = key[pos..=last_slash].find('/') {
                let dir_end = pos + rel_slash + 1;
                let dir_name = &key[..dir_end];
                if guard.written_keys.insert(dir_name.to_string()) {
                    let dir_opts =
                        SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                    let w = guard.writer.as_mut().unwrap();
                    w.add_directory(dir_name, dir_opts)
                        .with_context(|| format!("failed to add zip directory {dir_name}"))?;
                }
                pos = dir_end;
            }
        }

        let writer = guard
            .writer
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("zip writer already finalized"))?;
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(true);
        writer
            .start_file(key, options)
            .with_context(|| format!("failed to start zip entry {key}"))?;
        writer
            .write_all(data)
            .with_context(|| format!("failed to write zip entry {key}"))?;
        self.entry_count.fetch_add(1, Ordering::Relaxed);
        self.bytes_written
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    pub fn entry_count(&self) -> u64 {
        self.entry_count.load(Ordering::Relaxed)
    }

    /// Finalize the ZIP64 central directory, flush to disk, and atomically rename to final path.
    pub fn finish(&self) -> Result<u64> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("zip writer mutex poisoned"))?;
        let writer = guard
            .writer
            .take()
            .ok_or_else(|| anyhow::anyhow!("zip writer already finalized"))?;
        let mut buf = writer
            .finish()
            .context("failed to finalize ZIP64 archive")?;
        buf.flush().context("failed to flush ZIP64 archive")?;
        let file = buf
            .into_inner()
            .map_err(|e| anyhow::anyhow!("failed to unwrap BufWriter: {e}"))?;
        file.sync_all().ok();
        drop(file);

        let final_size = std::fs::metadata(&self.tmp_path)
            .map(|m| m.len())
            .unwrap_or(0);
        std::fs::rename(&self.tmp_path, &self.final_path).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                self.tmp_path.display(),
                self.final_path.display()
            )
        })?;
        Ok(final_size)
    }
}

impl Drop for ZipWriterStore {
    fn drop(&mut self) {
        // Clean up temp file if finish() was not called (e.g. error or panic).
        if self.tmp_path.exists() {
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

impl WritableStorageTraits for ZipWriterStore {
    fn set(&self, key: &StoreKey, value: Bytes) -> Result<(), StorageError> {
        self.write_entry(key.as_str(), &value)
            .map_err(|e| StorageError::Other(e.to_string()))
    }

    fn set_partial_many(
        &self,
        _key: &StoreKey,
        _offset_values: zarrs_storage::OffsetBytesIterator<'_>,
    ) -> Result<(), StorageError> {
        Err(StorageError::Other(
            "set_partial_many is not supported on ZipWriterStore".to_string(),
        ))
    }

    fn erase(&self, _key: &StoreKey) -> Result<(), StorageError> {
        // Brand-new write-only archive: omitting an all-fill-value chunk is a no-op.
        Ok(())
    }

    fn erase_prefix(&self, _prefix: &zarrs_storage::StorePrefix) -> Result<(), StorageError> {
        Err(StorageError::Other(
            "erase_prefix is not supported on ZipWriterStore".to_string(),
        ))
    }

    fn supports_set_partial(&self) -> bool {
        false
    }
}
