//! Safely streams validated ZIP entries to disk without overwriting anything.
//!
//! For each file entry we:
//! 1. Create a temporary file in the same folder as the final destination.
//! 2. Stream only `compressed_size` bytes from `data_offset` (Stored or Deflate).
//! 3. Update the CRC32 checksum and count extracted bytes as we write.
//! 4. Verify both the CRC32 checksum and uncompressed size match the ZIP header.
//! 5. Flush and sync the temp file, then close it.
//! 6. Atomically move it into place WITHOUT overwriting any existing file.
//!
//! If any step fails, `TempFileGuard` automatically deletes the temp file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::DeflateDecoder;

use crate::crc::Crc32;
use crate::entry::CompressionMethod;
use crate::error::{ExtractorError, Result};
use crate::validate::ValidatedEntry;

const STREAM_BUFFER_SIZE: usize = 64 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary returned after extraction finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractSummary {
    pub files_extracted: usize,
    pub dirs_created: usize,
    pub bytes_written: u64,
}

/// Automatically deletes a temporary file if we exit early due to an error.
struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn mark_committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Extract all pre-validated entries using the read-only archive reader.
pub fn extract_entries<R: Read + Seek>(
    reader: &mut R,
    entries: &[ValidatedEntry<'_>],
) -> Result<ExtractSummary> {
    let mut files_extracted = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written = 0u64;

    for item in entries {
        if item.entry.is_dir {
            if !item.target_path.exists() {
                fs::create_dir_all(&item.target_path)?;
                dirs_created += 1;
            }
            continue;
        }

        let written = extract_single_file(reader, item)?;
        files_extracted += 1;
        bytes_written = bytes_written.checked_add(written).ok_or_else(|| {
            ExtractorError::IntegerOverflow {
                context: "total extracted bytes".to_string(),
            }
        })?;
    }

    Ok(ExtractSummary {
        files_extracted,
        dirs_created,
        bytes_written,
    })
}

/// Stream one file entry to a temp file, verify CRC32 + size, flush, and commit safely.
fn extract_single_file<R: Read + Seek>(
    reader: &mut R,
    item: &ValidatedEntry<'_>,
) -> Result<u64> {
    let entry = item.entry;
    let target = &item.target_path;

    // Make sure the parent folder exists before creating our temp file.
    let parent = target.parent().ok_or_else(|| ExtractorError::UnsafePath {
        name: entry.name.clone(),
        reason: "target path has no parent directory".to_string(),
    })?;
    fs::create_dir_all(parent)?;

    // Check again right before writing (prevents wasting work if a file appeared).
    if target.symlink_metadata().is_ok() {
        return Err(ExtractorError::TargetAlreadyExists {
            path: target.clone(),
        });
    }

    let (mut temp_file, temp_path) = create_unique_temp_file(parent)?;
    let mut guard = TempFileGuard::new(temp_path);

    // Seek to where this entry's compressed bytes start inside the read-only ZIP.
    reader.seek(SeekFrom::Start(entry.data_offset))?;
    let limited = reader.take(entry.compressed_size);

    let (actual_crc, actual_size) = match entry.method {
        CompressionMethod::Stored => {
            stream_and_hash(limited, &mut temp_file, &entry.name, entry.uncompressed_size)?
        }
        CompressionMethod::Deflate => {
            let decoder = DeflateDecoder::new(limited);
            stream_and_hash(decoder, &mut temp_file, &entry.name, entry.uncompressed_size)?
        }
        CompressionMethod::Unsupported(method) => {
            return Err(ExtractorError::UnsupportedMethod {
                name: entry.name.clone(),
                method,
            });
        }
    };

    if actual_size != entry.uncompressed_size {
        return Err(ExtractorError::SizeMismatch {
            name: entry.name.clone(),
            expected: entry.uncompressed_size,
            actual: actual_size,
        });
    }

    if actual_crc != entry.crc32 {
        return Err(ExtractorError::CrcMismatch {
            name: entry.name.clone(),
            expected: entry.crc32,
            actual: actual_crc,
        });
    }

    // Flush buffered bytes and ask the OS to persist data before closing the file.
    temp_file.flush()?;
    temp_file.sync_all()?;
    // On Windows, a file handle must be closed before renaming/linking.
    drop(temp_file);

    commit_without_overwrite(guard.path(), target)?;
    guard.mark_committed();

    Ok(actual_size)
}

/// Copy bytes from `source` to `dest` in 64 KiB chunks while computing CRC32.
fn stream_and_hash<R: Read, W: Write>(
    mut source: R,
    dest: &mut W,
    entry_name: &str,
    expected_size: u64,
) -> Result<(u32, u64)> {
    let mut buffer = vec![0u8; STREAM_BUFFER_SIZE];
    let mut hasher = Crc32::new();
    let mut total_written = 0u64;

    loop {
        let bytes_read = source.read(&mut buffer).map_err(|err| {
            ExtractorError::InvalidArchive(format!(
                "Failed while reading/decompressing '{entry_name}': {err}"
            ))
        })?;
        if bytes_read == 0 {
            break;
        }

        let chunk = &buffer[..bytes_read];
        total_written = total_written
            .checked_add(bytes_read as u64)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: format!("extracted size for '{entry_name}'"),
            })?;

        // Stop early if an entry tries to decompress more bytes than it declared.
        if total_written > expected_size {
            return Err(ExtractorError::SizeMismatch {
                name: entry_name.to_string(),
                expected: expected_size,
                actual: total_written,
            });
        }

        hasher.update(chunk);
        dest.write_all(chunk)?;
    }

    Ok((hasher.finalize(), total_written))
}

/// Create a brand-new temp file in `dir` using `create_new(true)` so nothing is clobbered.
fn create_unique_temp_file(dir: &Path) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..100 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".zip_extract_{pid}_{seq}.tmp");
        let temp_path = dir.join(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((file, temp_path)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "Could not create a unique temporary file",
    ))
}

/// Move `temp_path` to `target_path` without overwriting an existing file.
///
/// On Windows, `std::fs::rename` overwrites existing destinations, so we use
/// `hard_link` + `remove_file` first: `hard_link` fails atomically if the
/// target already exists on NTFS. If a filesystem does not support hard links
/// (such as FAT32/exFAT), we verify non-existence and fall back to `rename`.
fn commit_without_overwrite(temp_path: &Path, target_path: &Path) -> Result<()> {
    match fs::hard_link(temp_path, target_path) {
        Ok(()) => {
            // Best-effort cleanup of the temporary link name.
            let _ = fs::remove_file(temp_path);
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            Err(ExtractorError::TargetAlreadyExists {
                path: target_path.to_path_buf(),
            })
        }
        Err(err) if err.kind() == ErrorKind::Unsupported => {
            if target_path.symlink_metadata().is_ok() {
                return Err(ExtractorError::TargetAlreadyExists {
                    path: target_path.to_path_buf(),
                });
            }
            fs::rename(temp_path, target_path)?;
            Ok(())
        }
        Err(err) => Err(ExtractorError::Io(err)),
    }
}
