//! Pre-extraction safety checks for every entry in the archive.
//!
//! We run ALL of these checks BEFORE creating any folders or writing any files.
//! That way, if entry #50 is encrypted, corrupted, overlapping, or tries to write
//! outside the output folder, entries #1..#49 are never touched either.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::entry::{ArchiveInfo, CompressionMethod, ZipEntry};
use crate::error::{ExtractorError, Result};

/// A validated entry paired with its safe, resolved destination path.
#[derive(Debug, Clone)]
pub struct ValidatedEntry<'a> {
    pub entry: &'a ZipEntry,
    pub target_path: PathBuf,
}

/// Byte range occupied by one entry's local header + compressed payload.
#[derive(Debug, Clone)]
struct ByteRange {
    start: u64,
    end: u64,
    name: String,
}

/// Validate every entry in `archive` against `output_dir`.
///
/// If this returns `Ok`, all entries are safe to extract:
/// - None are encrypted
/// - All use Stored (0) or Deflate (8)
/// - None are Unix symlinks
/// - None overlap in the ZIP file or extend past the Central Directory
/// - None escape `output_dir` or use unsafe Windows names
/// - No two entries collide on the same output path (case-insensitive)
/// - No destination file already exists
pub fn validate_archive<'a>(
    archive: &'a ArchiveInfo,
    output_dir: &Path,
) -> Result<Vec<ValidatedEntry<'a>>> {
    validate_archive_with_options(archive, output_dir, true)
}

/// Validate every entry in `archive` against `output_dir`.
///
/// When `reject_existing` is `false` (used by `--resume`), existing files are
/// allowed through validation so resume can verify their size and CRC32.
pub(crate) fn validate_archive_with_options<'a>(
    archive: &'a ArchiveInfo,
    output_dir: &Path,
    reject_existing: bool,
) -> Result<Vec<ValidatedEntry<'a>>> {
    let mut validated = Vec::with_capacity(archive.entries.len());
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut ranges: Vec<ByteRange> = Vec::with_capacity(archive.entries.len());

    for entry in &archive.entries {
        // 1. Refuse encrypted entries.
        if entry.is_encrypted() {
            return Err(ExtractorError::EncryptedEntry {
                name: entry.name.clone(),
            });
        }

        // 2. Refuse unsupported compression methods.
        if let CompressionMethod::Unsupported(method) = entry.method {
            return Err(ExtractorError::UnsupportedMethod {
                name: entry.name.clone(),
                method,
            });
        }

        // 3. Refuse Unix symlinks (could point outside the output directory).
        if entry.is_unix_symlink() {
            return Err(ExtractorError::UnsafePath {
                name: entry.name.clone(),
                reason: "symbolic links are not allowed in v0.1".to_string(),
            });
        }

        // 4. Validate the entry's path and resolve it inside `output_dir`.
        let (target_path, normalized_key) = resolve_safe_path(output_dir, &entry.name, entry.is_dir)?;

        // 5. Refuse duplicate paths (case-insensitive for Windows safety).
        if !seen_paths.insert(normalized_key) {
            return Err(ExtractorError::DuplicatePath {
                name: entry.name.clone(),
            });
        }

        // 6. Refuse to overwrite any existing file on disk (unless resuming).
        if reject_existing {
            if !entry.is_dir && target_path.symlink_metadata().is_ok() {
                return Err(ExtractorError::TargetAlreadyExists { path: target_path });
            }
            if entry.is_dir {
                if let Ok(meta) = target_path.symlink_metadata() {
                    if !meta.is_dir() {
                        return Err(ExtractorError::TargetAlreadyExists { path: target_path });
                    }
                }
            }
        }

        // 7. Record byte range for overlap and bounds checking.
        let data_end = entry
            .data_end()
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: format!("payload end offset for '{}'", entry.name),
            })?;

        if entry.data_offset <= entry.header_offset {
            return Err(ExtractorError::InvalidArchive(format!(
                "Entry '{}' has invalid header/data offset ordering",
                entry.name
            )));
        }

        if data_end > archive.central_dir_offset || data_end > archive.file_len {
            return Err(ExtractorError::InvalidArchive(format!(
                "Entry '{}' data extends past the start of the Central Directory or end of file",
                entry.name
            )));
        }

        ranges.push(ByteRange {
            start: entry.header_offset,
            end: data_end,
            name: entry.name.clone(),
        });

        validated.push(ValidatedEntry { entry, target_path });
    }

    // 8. Check all byte ranges for overlaps.
    ranges.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
    for pair in ranges.windows(2) {
        let prev = &pair[0];
        let next = &pair[1];
        if prev.end > next.start {
            return Err(ExtractorError::OverlappingEntries {
                first_name: prev.name.clone(),
                second_name: next.name.clone(),
            });
        }
    }

    Ok(validated)
}

/// Validate a ZIP entry path and resolve it strictly inside `output_dir`.
///
/// Returns `(resolved_path, lowercased_normalized_key)`.
fn resolve_safe_path(
    output_dir: &Path,
    raw_name: &str,
    is_dir: bool,
) -> Result<(PathBuf, String)> {
    if raw_name.is_empty() {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "entry path is empty".to_string(),
        });
    }

    if raw_name.contains('\0') {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "path contains a NUL byte".to_string(),
        });
    }

    // Reject leading slashes / backslashes (absolute paths or UNC paths like \\server\share).
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "absolute paths are not allowed".to_string(),
        });
    }

    // Reject Windows drive prefixes like "C:" or "C:\foo".
    let bytes = raw_name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "Windows drive prefixes are not allowed".to_string(),
        });
    }

    let trimmed = raw_name.trim_end_matches(|c| c == '/' || c == '\\');
    if trimmed.is_empty() {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "path contains only slashes".to_string(),
        });
    }

    let mut clean_parts: Vec<&str> = Vec::new();
    for part in trimmed.split(|c| c == '/' || c == '\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ExtractorError::UnsafePath {
                name: raw_name.to_string(),
                reason: "parent directory traversal ('..') is not allowed".to_string(),
            });
        }

        // Check characters forbidden on Windows filesystems.
        if part
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20)
        {
            return Err(ExtractorError::UnsafePath {
                name: raw_name.to_string(),
                reason: format!("component '{part}' contains invalid Windows characters"),
            });
        }

        // Windows silently strips trailing dots and spaces, which can cause tricks/collisions.
        if part.ends_with(' ') || part.ends_with('.') {
            return Err(ExtractorError::UnsafePath {
                name: raw_name.to_string(),
                reason: format!("component '{part}' ends with a space or dot"),
            });
        }

        // Reject Windows reserved device names (CON, PRN, AUX, NUL, COM1-9, LPT1-9).
        if is_windows_reserved_name(part) {
            return Err(ExtractorError::UnsafePath {
                name: raw_name.to_string(),
                reason: format!("component '{part}' is a reserved Windows device name"),
            });
        }

        clean_parts.push(part);
    }

    if clean_parts.is_empty() {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "path resolves to the output root itself".to_string(),
        });
    }

    let mut target_path = output_dir.to_path_buf();
    for part in &clean_parts {
        target_path.push(part);
    }

    // Final safety belt: confirm resolved path still starts with `output_dir`.
    if !target_path.starts_with(output_dir) {
        return Err(ExtractorError::UnsafePath {
            name: raw_name.to_string(),
            reason: "resolved path escapes the output folder".to_string(),
        });
    }

    let normalized_key = clean_parts.join("/").to_ascii_lowercase();
    let _ = is_dir; // Directories and files share the same namespace on Windows.
    Ok((target_path, normalized_key))
}

/// Returns true for reserved Windows device names (with or without an extension).
fn is_windows_reserved_name(component: &str) -> bool {
    let base = component.split('.').next().unwrap_or(component);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}
