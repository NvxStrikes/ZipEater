//! Safe Windows CLI ZIP and ZIP64 extractor (v0.2).
//!
//! Default mode (v0.1):
//! 1. Open the source ZIP read-only (never modified or deleted).
//! 2. Parse every entry's metadata into our own `ZipEntry` structs (`reader`).
//! 3. Validate ALL entries before touching disk (`validate`).
//! 4. Stream each entry to a temp file, verify CRC32 + size, flush, and commit safely (`extract`).
//!
//! Opt-in `--shrink` mode (v0.2):
//! Opens the source ZIP exclusively, simulates disk space, writes & syncs an
//! append-only `serde_json` journal next to the ZIP, and extracts/truncates
//! entries from highest `header_offset` to lowest. No resume yet (v0.3).

pub mod crc;
pub mod entry;
pub mod error;
pub mod extract;
pub mod journal;
pub mod progress;
pub mod reader;
pub mod resume;
pub mod shrink;
pub mod sparse;
pub mod validate;

use std::fs::{self, File};
use std::path::Path;

use error::Result;
use extract::ExtractSummary;
pub use progress::{ProgressEvent, RunHooks, RunPhase};
pub use resume::{inspect_resume, resume_zip, resume_zip_with_hooks, ResumePreview};
pub use shrink::{
    recommend_auto_huge, shrink_zip, shrink_zip_huge, shrink_zip_huge_with_hooks,
    shrink_zip_with_hooks, AutoHugeDecision, ShrinkSummary,
};

/// Open `zip_path` read-only, inspect and validate every entry, then extract into `output_dir`.
pub fn extract_zip(zip_path: &Path, output_dir: &Path) -> Result<ExtractSummary> {
    let mut hooks = RunHooks::none();
    extract_zip_with_hooks(zip_path, output_dir, &mut hooks)
}

/// Same as [`extract_zip`] with optional progress reporting and cooperative safe stop.
pub fn extract_zip_with_hooks(
    zip_path: &Path,
    output_dir: &Path,
    hooks: &mut RunHooks<'_>,
) -> Result<ExtractSummary> {
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Scanning,
    });
    // Strictly read-only handle — we never write to, rename, or delete the source archive.
    let mut archive_file = File::open(zip_path)?;

    // Step 1: Read every entry's header offset, data offset, compressed size, CRC32, and method.
    let archive_info = reader::read_archive_info(&mut archive_file)?;

    // Ensure the output folder exists so we can validate paths cleanly against it.
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Validating,
    });
    if !output_dir.exists() {
        fs::create_dir_all(output_dir)?;
    }
    let canonical_output = fs::canonicalize(output_dir)?;

    // Step 2: Check ALL entries before creating any extracted files.
    let validated = validate::validate_archive(&archive_info, &canonical_output)?;

    // Step 3: Stream each file to a temp file, verify CRC32, flush, and commit without overwriting.
    extract::extract_entries_with_hooks(&mut archive_file, &validated, hooks)
}
