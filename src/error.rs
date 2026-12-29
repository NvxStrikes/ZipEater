//! Friendly error types for the extractor.
//!
//! Instead of returning vague error strings, we define an enum (`ExtractorError`)
//! where each variant names a specific thing that can go wrong.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Every kind of error our v0.1 ZIP extractor can return.
#[derive(Debug)]
pub enum ExtractorError {
    /// Something failed while reading or writing a file on disk.
    Io(io::Error),
    /// The file does not look like a valid ZIP archive, or is truncated/corrupted.
    InvalidArchive(String),
    /// Multi-disk / split archives are not supported in v0.1.
    MultiDiskUnsupported,
    /// An entry is encrypted (traditional PKWARE or AES).
    EncryptedEntry { name: String },
    /// An entry uses a compression method other than Stored (0) or Deflate (8).
    UnsupportedMethod { name: String, method: u16 },
    /// Two entries claim overlapping byte ranges inside the ZIP file.
    OverlappingEntries {
        first_name: String,
        second_name: String,
    },
    /// An entry's path tries to escape the output folder or is invalid on Windows.
    UnsafePath { name: String, reason: String },
    /// Two entries map to the same output path (case-insensitive on Windows).
    DuplicatePath { name: String },
    /// The file we want to create already exists on disk (we never overwrite).
    TargetAlreadyExists { path: PathBuf },
    /// The extracted bytes did not match the CRC32 checksum stored in the ZIP.
    CrcMismatch {
        name: String,
        expected: u32,
        actual: u32,
    },
    /// The number of extracted bytes did not match the declared uncompressed size.
    SizeMismatch {
        name: String,
        expected: u64,
        actual: u64,
    },
    /// The ZIP file's local header disagrees with the central directory.
    HeaderMismatch { name: String, detail: String },
    /// A number overflowed while calculating offsets or sizes.
    IntegerOverflow { context: String },
    /// User did not confirm `--shrink` with exact `YES`.
    ShrinkCancelled,
    /// Not enough free disk space to complete the shrink run safely.
    InsufficientSpace {
        location: String,
        required: u64,
        available: u64,
    },
    /// A journal file already exists next to the archive (we never overwrite it).
    JournalAlreadyExists { path: PathBuf },
    /// The shrink journal file is corrupted or unreadable.
    InvalidJournal(String),
    /// Shrink failed after at least one entry had already been truncated from the ZIP.
    ShrinkPartialFailure {
        journal_path: PathBuf,
        current_zip_len: u64,
        cause: Box<ExtractorError>,
    },
    /// Journal was incomplete, but the source ZIP is completely untouched.
    JournalIncompleteSafeToRestart {
        journal_path: PathBuf,
        zip_path: PathBuf,
        detail: String,
    },
    /// Resume refused because the ZIP, journal, or existing files do not match.
    ResumeMismatch(String),
    /// Operation was stopped safely via cooperative cancellation (`stop_flag`).
    Cancelled,
}

impl fmt::Display for ExtractorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractorError::Io(err) => write!(f, "I/O error: {err}"),
            ExtractorError::InvalidArchive(msg) => write!(f, "Invalid ZIP archive: {msg}"),
            ExtractorError::MultiDiskUnsupported => {
                write!(f, "Multi-disk (split) ZIP archives are not supported in v0.1")
            }
            ExtractorError::EncryptedEntry { name } => {
                write!(f, "Refusing encrypted entry: '{name}'")
            }
            ExtractorError::UnsupportedMethod { name, method } => write!(
                f,
                "Unsupported compression method {method} for entry '{name}' (only Stored=0 and Deflate=8 are supported)"
            ),
            ExtractorError::OverlappingEntries {
                first_name,
                second_name,
            } => write!(
                f,
                "Overlapping entries detected: '{first_name}' overlaps '{second_name}'"
            ),
            ExtractorError::UnsafePath { name, reason } => {
                write!(f, "Unsafe path '{name}': {reason}")
            }
            ExtractorError::DuplicatePath { name } => {
                write!(f, "Duplicate output path detected for entry '{name}'")
            }
            ExtractorError::TargetAlreadyExists { path } => {
                write!(f, "Refusing to overwrite existing file: {}", path.display())
            }
            ExtractorError::CrcMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "CRC32 mismatch for '{name}': expected 0x{expected:08x}, got 0x{actual:08x}"
            ),
            ExtractorError::SizeMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "Size mismatch for '{name}': expected {expected} bytes, extracted {actual} bytes"
            ),
            ExtractorError::HeaderMismatch { name, detail } => {
                write!(f, "Header mismatch for '{name}': {detail}")
            }
            ExtractorError::IntegerOverflow { context } => {
                write!(f, "Integer overflow while computing {context}")
            }
            ExtractorError::ShrinkCancelled => {
                write!(f, "Shrink cancelled: confirmation was not exact 'YES'")
            }
            ExtractorError::InsufficientSpace {
                location,
                required,
                available,
            } => write!(
                f,
                "Insufficient free space on {location}: need {required} byte(s), only {available} byte(s) available"
            ),
            ExtractorError::JournalAlreadyExists { path } => write!(
                f,
                "Refusing to overwrite existing journal file: {}",
                path.display()
            ),
            ExtractorError::InvalidJournal(msg) => write!(f, "Invalid shrink journal: {msg}"),
            ExtractorError::ShrinkPartialFailure {
                journal_path,
                current_zip_len,
                cause,
            } => write!(
                f,
                "{cause}\nWARNING: The source ZIP is now PARTIAL ({current_zip_len} byte(s) remaining).\nDO NOT delete the journal file — it is needed to recover the remaining entries:\n  {}",
                journal_path.display()
            ),
            ExtractorError::JournalIncompleteSafeToRestart {
                journal_path,
                zip_path,
                detail,
            } => write!(
                f,
                "Incomplete journal ({detail}), but the source ZIP ({}) is untouched.\nIt is safe to start over (remove or move the incomplete journal first: {}).",
                zip_path.display(),
                journal_path.display()
            ),
            ExtractorError::ResumeMismatch(msg) => write!(f, "Cannot resume: {msg}"),
            ExtractorError::Cancelled => write!(f, "Operation stopped safely at user request"),
        }
    }
}

impl std::error::Error for ExtractorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExtractorError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ExtractorError {
    fn from(err: io::Error) -> Self {
        ExtractorError::Io(err)
    }
}

/// Shorthand `Result` type used across the crate.
pub type Result<T> = std::result::Result<T, ExtractorError>;
