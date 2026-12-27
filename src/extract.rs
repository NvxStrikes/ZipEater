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

        let written = extract_single_file_with_options(reader, item, false)?;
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
///
/// When `write_through` is true (used by `--shrink`), Windows `MoveFileExW` also
/// passes `MOVEFILE_WRITE_THROUGH` so the rename metadata is flushed before returning.
pub(crate) fn extract_single_file_with_options<R: Read + Seek>(
    reader: &mut R,
    item: &ValidatedEntry<'_>,
    write_through: bool,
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

    commit_without_overwrite(guard.path(), target, write_through)?;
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

/// Returns true if `file_name` strictly matches ZipEater's own temporary file
/// pattern: `.zip_extract_<digits>_<digits>.tmp`.
pub(crate) fn is_zipeater_temp_file(file_name: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(".zip_extract_") else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(".tmp") else {
        return false;
    };
    let Some((pid_part, seq_part)) = middle.split_once('_') else {
        return false;
    };
    !pid_part.is_empty()
        && !seq_part.is_empty()
        && pid_part.bytes().all(|b| b.is_ascii_digit())
        && seq_part.bytes().all(|b| b.is_ascii_digit())
}

/// Stream an existing file on disk and verify its exact byte size and CRC32.
pub(crate) fn verify_existing_file_crc_and_size(
    path: &Path,
    expected_size: u64,
    expected_crc32: u32,
) -> Result<bool> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Ok(false);
    }
    if meta.len() != expected_size {
        return Ok(false);
    }

    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; STREAM_BUFFER_SIZE];
    let mut hasher = Crc32::new();
    let mut total = 0u64;

    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64).ok_or_else(|| {
            ExtractorError::IntegerOverflow {
                context: format!("verifying existing file {}", path.display()),
            }
        })?;
        hasher.update(&buffer[..n]);
    }

    Ok(total == expected_size && hasher.finalize() == expected_crc32)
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

/// Convert a Windows path into a `\\?\` extended-length path so `MoveFileExW`
/// works past the legacy 260-character `MAX_PATH` limit.
///
/// Handles:
/// - Already-extended paths (`\\?\...`, `\\.\...`) — left unchanged
/// - UNC paths (`\\server\share\...`) — converted to `\\?\UNC\server\share\...`
/// - Relative paths — joined against the current directory first
/// - Forward slashes — converted to backslashes (`\\?\` disables auto-normalization)
#[cfg(windows)]
pub(crate) fn to_extended_length_wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Convert UTF-16 wide units directly so non-UTF-8 Windows paths are preserved.
    let mut wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    for unit in &mut wide {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        }
    }

    let bs = b'\\' as u16;
    let qm = b'?' as u16;
    let dot = b'.' as u16;

    // Already verbatim/device path: `\\?\...` or `\\.\...`
    if wide.len() >= 4
        && wide[0] == bs
        && wide[1] == bs
        && (wide[2] == qm || wide[2] == dot)
        && wide[3] == bs
    {
        wide.push(0);
        return Ok(wide);
    }

    // UNC path: `\\server\share\...` -> `\\?\UNC\server\share\...`
    if wide.len() >= 2 && wide[0] == bs && wide[1] == bs {
        let mut out: Vec<u16> = OsStr::new(r"\\?\UNC\").encode_wide().collect();
        out.extend_from_slice(&wide[2..]);
        out.push(0);
        return Ok(out);
    }

    // Drive-letter absolute path: `C:\...` -> `\\?\C:\...`
    let mut out: Vec<u16> = OsStr::new(r"\\?\").encode_wide().collect();
    out.extend_from_slice(&wide);
    out.extend(once(0));
    Ok(out)
}

/// Move `temp_path` to `target_path` without overwriting an existing file.
///
/// On Windows, `std::fs::rename` passes `MOVEFILE_REPLACE_EXISTING`, which
/// silently overwrites existing files. Calling `MoveFileExW` directly without
/// `MOVEFILE_REPLACE_EXISTING` lets the OS refuse existing targets atomically
/// across NTFS, exFAT, and FAT32 alike — with no TOCTOU race and no extra crates.
///
/// When `write_through` is true (used in `--shrink` mode), `MOVEFILE_WRITE_THROUGH`
/// is set so the call waits until the file's directory update is flushed to disk.
#[cfg(windows)]
fn commit_without_overwrite(
    temp_path: &Path,
    target_path: &Path,
    write_through: bool,
) -> Result<()> {
    extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;

    let src = to_extended_length_wide(temp_path)?;
    let dst = to_extended_length_wide(target_path)?;

    // Deliberately omits `MOVEFILE_REPLACE_EXISTING` (0x1).
    let flags = if write_through {
        MOVEFILE_WRITE_THROUGH
    } else {
        0
    };
    let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) };
    if ok != 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(ERROR_ALREADY_EXISTS) | Some(ERROR_FILE_EXISTS) => {
            Err(ExtractorError::TargetAlreadyExists {
                path: target_path.to_path_buf(),
            })
        }
        _ => Err(ExtractorError::Io(err)),
    }
}

/// Move `temp_path` to `target_path` without overwriting on non-Windows targets.
#[cfg(not(windows))]
fn commit_without_overwrite(
    temp_path: &Path,
    target_path: &Path,
    _write_through: bool,
) -> Result<()> {
    match fs::hard_link(temp_path, target_path) {
        Ok(()) => {
            let _ = fs::remove_file(temp_path);
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            Err(ExtractorError::TargetAlreadyExists {
                path: target_path.to_path_buf(),
            })
        }
        Err(err) => Err(ExtractorError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "zipeater_extract_unit_{label}_{}_{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn commit_without_overwrite_moves_temp_to_new_target() {
        let dir = TestDir::new("move_ok");
        let temp_path = dir.0.join("staging.tmp");
        let target_path = dir.0.join("final.txt");
        fs::write(&temp_path, b"fresh data").unwrap();

        commit_without_overwrite(&temp_path, &target_path, false).expect("commit should succeed");

        assert!(!temp_path.exists());
        assert_eq!(fs::read(&target_path).unwrap(), b"fresh data");
    }

    #[test]
    fn commit_without_overwrite_refuses_existing_target() {
        let dir = TestDir::new("no_overwrite");
        let temp_path = dir.0.join("staging.tmp");
        let target_path = dir.0.join("existing.txt");
        fs::write(&temp_path, b"new data").unwrap();
        fs::write(&target_path, b"original data").unwrap();

        let err = commit_without_overwrite(&temp_path, &target_path, true).unwrap_err();
        assert!(matches!(err, ExtractorError::TargetAlreadyExists { .. }));
        assert_eq!(fs::read(&target_path).unwrap(), b"original data");
        assert!(temp_path.exists());
    }

    #[test]
    fn commit_without_overwrite_handles_paths_longer_than_260_chars() {
        let dir = TestDir::new("long_path");
        // Build nested directories so the final file path exceeds Windows MAX_PATH (260).
        let mut nested = dir.0.clone();
        while nested.as_os_str().to_string_lossy().len() < 260 {
            nested.push("very_long_directory_segment_name_for_testing");
        }
        let extended_nested = if cfg!(windows) {
            PathBuf::from(format!(r"\\?\{}", nested.display()))
        } else {
            nested.clone()
        };
        fs::create_dir_all(&extended_nested).expect("create long nested dirs");

        let temp_path = nested.join("staging_long_file.tmp");
        let target_path = nested.join("extracted_long_file.txt");
        let target_len = target_path.as_os_str().to_string_lossy().len();
        assert!(
            target_len > 260,
            "expected target path > 260 chars, got {target_len}"
        );

        let extended_temp = if cfg!(windows) {
            PathBuf::from(format!(r"\\?\{}", temp_path.display()))
        } else {
            temp_path.clone()
        };
        let extended_target = if cfg!(windows) {
            PathBuf::from(format!(r"\\?\{}", target_path.display()))
        } else {
            target_path.clone()
        };
        fs::write(&extended_temp, b"long path payload").expect("write temp file");

        // Call with plain (non-\\?\) paths to exercise MoveFileExW directly on >260 char paths.
        commit_without_overwrite(&temp_path, &target_path, true)
            .expect("commit should succeed for path > 260 chars");

        assert!(!extended_temp.exists());
        assert_eq!(fs::read(&extended_target).unwrap(), b"long path payload");

        // Also confirm no-overwrite still holds on >260 char paths.
        fs::write(&extended_temp, b"second attempt").expect("write second temp");
        let err = commit_without_overwrite(&temp_path, &target_path, true).unwrap_err();
        assert!(matches!(err, ExtractorError::TargetAlreadyExists { .. }));
        assert_eq!(fs::read(&extended_target).unwrap(), b"long path payload");
    }

    #[cfg(windows)]
    #[test]
    fn to_extended_length_wide_handles_drive_unc_verbatim_and_relative_paths() {
        let decode = |w: Vec<u16>| -> String {
            assert_eq!(w.last().copied(), Some(0));
            String::from_utf16(&w[..w.len() - 1]).expect("valid utf-16")
        };

        assert_eq!(
            decode(to_extended_length_wide(Path::new(r"C:\folder\file.txt")).unwrap()),
            r"\\?\C:\folder\file.txt"
        );
        assert_eq!(
            decode(to_extended_length_wide(Path::new(r"\\?\C:\folder\file.txt")).unwrap()),
            r"\\?\C:\folder\file.txt"
        );
        assert_eq!(
            decode(to_extended_length_wide(Path::new(r"\\server\share\dir\file.txt")).unwrap()),
            r"\\?\UNC\server\share\dir\file.txt"
        );
        let rel = decode(to_extended_length_wide(Path::new("sub/file.txt")).unwrap());
        assert!(rel.starts_with(r"\\?\"), "got {rel}");
        assert!(rel.ends_with(r"\sub\file.txt"), "got {rel}");
    }
}
