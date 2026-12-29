//! Opt-in v0.2 shrink-while-extracting mode.
//!
//! Safety guarantees in v0.2:
//! - Off by default; only runs with `--shrink` AND exact `YES` confirmation.
//! - Opens the source ZIP with exclusive access (`share_mode(0)` on Windows).
//! - Runs all v0.1 validation checks before creating a journal or touching the ZIP.
//! - Simulates disk usage across the full run (same volume vs different volume),
//!   including cluster rounding, journal size, and a safety margin.
//! - Saves an append-only `serde_json` journal next to the ZIP and syncs it to
//!   disk before truncating anything. Never overwrites an existing journal.
//! - Processes entries from highest `header_offset` to lowest.
//! - Per entry: extract → verify CRC32 & size → flush/sync → finalize with
//!   `MOVEFILE_WRITE_THROUGH` (never overwriting) → log `extracted` → truncate
//!   the ZIP to `entry.header_offset` → sync → log `truncated`.
//! - Stops immediately on any error without truncating further.
//! - No resume yet (planned for v0.3).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::entry::{ArchiveInfo, CompressionMethod, ZipEntry};
use crate::error::{ExtractorError, Result};
use crate::extract;
use crate::journal::{self, JournalWriter};
use crate::progress::{ProgressEvent, RunHooks, RunPhase};
use crate::sparse;
use crate::validate::{self, ValidatedEntry};

const MIN_SAFETY_MARGIN_BYTES: u64 = 64 * 1024;

/// Summary returned after shrink mode completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrinkSummary {
    pub files_extracted: usize,
    pub dirs_created: usize,
    pub bytes_written: u64,
    pub original_zip_bytes: u64,
    pub final_zip_bytes: u64,
    pub journal_path: PathBuf,
}

/// Disk-space plan computed by simulating the shrink run in processing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpacePlan {
    pub same_volume: bool,
    pub peak_bytes: u64,
    pub journal_on_disk_bytes: u64,
    pub safety_margin_bytes: u64,
    pub required_output_bytes: u64,
    pub required_journal_bytes: u64,
}

/// Round `size` up to the next multiple of `cluster_size` (minimum 1 when `size > 0`).
pub fn round_up_to_cluster(size: u64, cluster_size: u64) -> u64 {
    if size == 0 || cluster_size <= 1 {
        return size;
    }
    let rem = size % cluster_size;
    if rem == 0 {
        size
    } else {
        size.saturating_add(cluster_size - rem)
    }
}

/// Return `path.parent()`, treating `None` or an empty parent (`""`) as `"."`.
///
/// In Rust, `Path::new("archive.zip").parent()` returns `Some(Path::new(""))`
/// rather than `None`. Treating empty as `"."` ensures Windows volume lookups
/// work cleanly for bare relative filenames.
pub fn parent_or_current_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Check that the user typed exact case-sensitive `YES` (allowing only `\n` / `\r\n`).
pub fn is_confirmed(input: &str) -> bool {
    input.trim_end_matches(&['\r', '\n'][..]) == "YES"
}

/// Simulate free-space requirements in exact processing order (highest `header_offset` first).
///
/// - **Same volume:** at each step, extra space needed is
///   `everything extracted so far - compressed bytes already freed + current file`,
///   rounded up per file to `output_cluster_size`, plus rounded journal size and safety margin.
/// - **Different volume:** output volume needs the sum of all cluster-rounded extracted
///   files plus a safety margin; journal volume separately needs the rounded journal size
///   plus a safety margin.
pub fn calculate_shrink_space(
    original_zip_len: u64,
    entries_desc: &[&ZipEntry],
    journal_raw_bytes: u64,
    same_volume: bool,
    output_cluster_size: u64,
    journal_cluster_size: u64,
) -> Result<SpacePlan> {
    calculate_shrink_space_with_punching(
        original_zip_len,
        entries_desc,
        journal_raw_bytes,
        same_volume,
        output_cluster_size,
        journal_cluster_size,
        false,
    )
}

/// Simulate free-space requirements with optional NTFS hole punching for Stored entries.
///
/// When `punch_stored` is true and both paths are on the same NTFS volume, Stored
/// entries only need at most one chunk (`PUNCH_CHUNK_SIZE`) plus one unaligned
/// sparse boundary (`SPARSE_UNIT_SIZE`) extra in flight while prior chunks are
/// punched behind the read position. Deflate entries still require their full size.
pub fn calculate_shrink_space_with_punching(
    original_zip_len: u64,
    entries_desc: &[&ZipEntry],
    journal_raw_bytes: u64,
    same_volume: bool,
    output_cluster_size: u64,
    journal_cluster_size: u64,
    punch_stored: bool,
) -> Result<SpacePlan> {
    let out_cluster = output_cluster_size.max(1);
    let jrn_cluster = journal_cluster_size.max(1);

    if same_volume {
        let mut current_zip_len = original_zip_len;
        let mut extracted_on_disk = 0u64;
        let mut peak_bytes = 0u64;

        for entry in entries_desc {
            let file_on_disk = if entry.is_dir {
                0
            } else {
                round_up_to_cluster(entry.uncompressed_size, out_cluster)
            };
            let freed_from_zip = original_zip_len.saturating_sub(current_zip_len);

            let step_extra = if punch_stored && !entry.is_dir && entry.method == CompressionMethod::Stored {
                // Chunked Stored entry punches behind the read head on the same volume,
                // leaving at most one 4 MiB chunk + one 64 KiB alignment tail in flight.
                let in_flight = entry
                    .uncompressed_size
                    .min(sparse::PUNCH_CHUNK_SIZE)
                    .saturating_add(sparse::SPARSE_UNIT_SIZE);
                round_up_to_cluster(in_flight, out_cluster)
            } else {
                file_on_disk
            };

            let step_total = extracted_on_disk
                .checked_add(step_extra)
                .ok_or_else(|| ExtractorError::IntegerOverflow {
                    context: "space simulation step total".to_string(),
                })?;
            let step_needed = step_total.saturating_sub(freed_from_zip);
            peak_bytes = peak_bytes.max(step_needed);

            // After completion: Deflate freed only its compressed size; Stored freed its full size.
            extracted_on_disk = extracted_on_disk
                .checked_add(file_on_disk)
                .ok_or_else(|| ExtractorError::IntegerOverflow {
                    context: "space simulation extracted total".to_string(),
                })?;
            current_zip_len = current_zip_len.min(entry.header_offset);
        }

        let journal_on_disk = round_up_to_cluster(journal_raw_bytes, out_cluster);
        let safety_margin = (peak_bytes / 20).max(out_cluster).max(MIN_SAFETY_MARGIN_BYTES);
        let required_output_bytes = peak_bytes
            .checked_add(journal_on_disk)
            .and_then(|v| v.checked_add(safety_margin))
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: "required same-volume space".to_string(),
            })?;

        Ok(SpacePlan {
            same_volume: true,
            peak_bytes,
            journal_on_disk_bytes: journal_on_disk,
            safety_margin_bytes: safety_margin,
            required_output_bytes,
            required_journal_bytes: 0,
        })
    } else {
        let mut total_extracted = 0u64;
        for entry in entries_desc {
            if !entry.is_dir {
                let file_on_disk = round_up_to_cluster(entry.uncompressed_size, out_cluster);
                total_extracted = total_extracted
                    .checked_add(file_on_disk)
                    .ok_or_else(|| ExtractorError::IntegerOverflow {
                        context: "space simulation cross-volume total".to_string(),
                    })?;
            }
        }

        let journal_on_disk = round_up_to_cluster(journal_raw_bytes, jrn_cluster);
        let safety_margin = (total_extracted / 20)
            .max(out_cluster)
            .max(MIN_SAFETY_MARGIN_BYTES);
        let required_output_bytes = total_extracted
            .checked_add(safety_margin)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: "required output-volume space".to_string(),
            })?;
        let journal_margin = jrn_cluster.max(MIN_SAFETY_MARGIN_BYTES);
        let required_journal_bytes = journal_on_disk
            .checked_add(journal_margin)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: "required journal-volume space".to_string(),
            })?;

        Ok(SpacePlan {
            same_volume: false,
            peak_bytes: total_extracted,
            journal_on_disk_bytes: journal_on_disk,
            safety_margin_bytes: safety_margin,
            required_output_bytes,
            required_journal_bytes,
        })
    }
}

/// Open `zip_path` with exclusive access so no other process can read, write, or delete it.
pub fn open_exclusive(zip_path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    opts.open(zip_path)
}

/// Recommendation from checking whether `--huge` mode should be used automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoHugeDecision {
    /// Normal `--shrink` already fits (or no Stored entry / not NTFS / huge also doesn't fit).
    Normal,
    /// Normal `--shrink` does NOT fit, but `--shrink --huge` DOES fit on NTFS for Stored entries.
    UseHuge {
        normal_required_bytes: u64,
        huge_required_bytes: u64,
        available_bytes: u64,
        reason: String,
    },
    /// Neither normal `--shrink` nor `--shrink --huge` fits in available free space.
    InsufficientSpace {
        normal_required_bytes: u64,
        huge_required_bytes: Option<u64>,
        available_bytes: u64,
        reason: String,
    },
}

/// Decide whether `--huge` should be picked automatically for a shrink run.
///
/// Picks `UseHuge` **only** when:
/// 1. At least one non-directory `Stored` entry exists,
/// 2. The archive is on NTFS with `FILE_SUPPORTS_SPARSE_FILES` (`ntfs_sparse_ok`),
/// 3. Normal shrink does **not** fit in `available_bytes`, AND
/// 4. Huge (hole-punched) shrink **does** fit in `available_bytes`.
pub fn recommend_auto_huge(
    original_zip_len: u64,
    entries_desc: &[&ZipEntry],
    journal_raw_bytes: u64,
    same_volume: bool,
    output_cluster_size: u64,
    journal_cluster_size: u64,
    output_available_bytes: u64,
    ntfs_sparse_ok: bool,
) -> Result<AutoHugeDecision> {
    let normal_plan = calculate_shrink_space_with_punching(
        original_zip_len,
        entries_desc,
        journal_raw_bytes,
        same_volume,
        output_cluster_size,
        journal_cluster_size,
        false,
    )?;

    if output_available_bytes >= normal_plan.required_output_bytes {
        return Ok(AutoHugeDecision::Normal);
    }

    let has_stored = entries_desc
        .iter()
        .any(|e| !e.is_dir && e.method == CompressionMethod::Stored);
    if !same_volume || !ntfs_sparse_ok || !has_stored {
        let reason = if !has_stored {
            "Archive has no Stored entries (Deflate entries cannot be hole-punched)."
        } else if !same_volume {
            "ZIP and output folder are on different volumes, so hole punching cannot free space for extraction."
        } else {
            "ZIP volume is not NTFS with sparse file support."
        }
        .to_string();
        return Ok(AutoHugeDecision::InsufficientSpace {
            normal_required_bytes: normal_plan.required_output_bytes,
            huge_required_bytes: None,
            available_bytes: output_available_bytes,
            reason,
        });
    }

    let huge_plan = calculate_shrink_space_with_punching(
        original_zip_len,
        entries_desc,
        journal_raw_bytes,
        same_volume,
        output_cluster_size,
        journal_cluster_size,
        true,
    )?;

    if output_available_bytes >= huge_plan.required_output_bytes {
        Ok(AutoHugeDecision::UseHuge {
            normal_required_bytes: normal_plan.required_output_bytes,
            huge_required_bytes: huge_plan.required_output_bytes,
            available_bytes: output_available_bytes,
            reason: format!(
                "Normal shrink needs {} bytes, but only {} bytes are free. Hole punching on NTFS reduces peak space to {} bytes for Stored entries.",
                normal_plan.required_output_bytes,
                output_available_bytes,
                huge_plan.required_output_bytes
            ),
        })
    } else {
        Ok(AutoHugeDecision::InsufficientSpace {
            normal_required_bytes: normal_plan.required_output_bytes,
            huge_required_bytes: Some(huge_plan.required_output_bytes),
            available_bytes: output_available_bytes,
            reason: format!(
                "Not enough free space: normal shrink needs {} bytes, huge mode needs {} bytes, only {} bytes are free.",
                normal_plan.required_output_bytes,
                huge_plan.required_output_bytes,
                output_available_bytes
            ),
        })
    }
}

/// Public entry point for `--shrink` mode.
///
/// Caller must have already confirmed the user typed exact `YES`.
pub fn shrink_zip(zip_path: &Path, output_dir: &Path) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    shrink_zip_internal(zip_path, output_dir, None, false, &mut hooks)
}

/// Public entry point for `--shrink` mode with progress and safe-stop hooks.
pub fn shrink_zip_with_hooks(
    zip_path: &Path,
    output_dir: &Path,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    shrink_zip_internal(zip_path, output_dir, None, false, hooks)
}

/// Public entry point for `--shrink --huge` mode (NTFS hole punching for Stored entries).
///
/// Caller must have already confirmed the user typed exact `YES`.
pub fn shrink_zip_huge(zip_path: &Path, output_dir: &Path) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    shrink_zip_internal(zip_path, output_dir, None, true, &mut hooks)
}

/// Public entry point for `--shrink --huge` mode with progress and safe-stop hooks.
pub fn shrink_zip_huge_with_hooks(
    zip_path: &Path,
    output_dir: &Path,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    shrink_zip_internal(zip_path, output_dir, None, true, hooks)
}

/// Check if `<zip>.zipeater.journal` already exists BEFORE trying to parse the ZIP.
///
/// After a crash, the ZIP may no longer have a Central Directory, so inspecting
/// the journal first gives the user the exact `--resume` command (or tells them
/// the run already finished) instead of a confusing "missing EOCD" error.
fn check_existing_journal_before_parse(zip_path: &Path) -> Result<()> {
    let jpath = journal::journal_path_for(zip_path);
    if !jpath.exists() {
        return Ok(());
    }

    let detail = match journal::read_journal(&jpath) {
        Ok(records) => {
            let mut expected_entries: Option<usize> = None;
            let mut truncated_count = 0usize;
            for rec in &records {
                match rec {
                    journal::JournalRecord::Header { entry_count, .. } => {
                        expected_entries = Some(*entry_count);
                    }
                    journal::JournalRecord::Truncated { .. } => {
                        truncated_count += 1;
                    }
                    _ => {}
                }
            }
            match expected_entries {
                Some(total) if truncated_count >= total => {
                    format!(
                        "The shrink run recorded in this journal is ALREADY FINISHED ({truncated_count}/{total} entries truncated)."
                    )
                }
                Some(total) => {
                    let remaining = total.saturating_sub(truncated_count);
                    format!(
                        "The shrink run is UNFINISHED ({remaining} of {total} entry/entries remaining).\nTo resume, run:\n  zipeater --resume \"{}\"",
                        jpath.display()
                    )
                }
                None => format!(
                    "The journal exists but has no complete header. Inspect or remove it before starting over."
                ),
            }
        }
        Err(_) => {
            "The journal exists but could not be parsed cleanly. Inspect or move it before starting over."
                .to_string()
        }
    };

    Err(ExtractorError::InvalidJournal(format!(
        "Journal already exists at {}: {detail}",
        jpath.display()
    )))
}

/// Internal entry point allowing tests to inject simulated free space without filling a real drive.
pub fn shrink_zip_with_free_space_override(
    zip_path: &Path,
    output_dir: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    shrink_zip_internal(zip_path, output_dir, free_space_override, false, &mut hooks)
}

/// Internal entry point for `--shrink` with hooks and injectable free space for tests.
pub fn shrink_zip_with_hooks_and_override(
    zip_path: &Path,
    output_dir: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    shrink_zip_internal(zip_path, output_dir, free_space_override, false, hooks)
}

/// Internal entry point for `--shrink --huge` with injectable free space for tests.
pub fn shrink_zip_huge_with_free_space_override(
    zip_path: &Path,
    output_dir: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    shrink_zip_internal(zip_path, output_dir, free_space_override, true, &mut hooks)
}

/// Internal entry point for `--shrink --huge` with hooks and injectable free space for tests.
pub fn shrink_zip_huge_with_hooks_and_override(
    zip_path: &Path,
    output_dir: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    shrink_zip_internal(zip_path, output_dir, free_space_override, true, hooks)
}

fn shrink_zip_internal(
    zip_path: &Path,
    output_dir: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
    punch_stored: bool,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Scanning,
    });

    // 0. Check for an existing journal BEFORE trying to parse the ZIP.
    check_existing_journal_before_parse(zip_path)?;

    // 0b. In `--huge` mode, refuse early on non-NTFS or non-sparse volumes.
    if punch_stored {
        sparse::ensure_ntfs_sparse_supported(zip_path)?;
    }

    // 1. Open source ZIP with exclusive access.
    let mut archive_file = open_exclusive(zip_path)?;

    // 2. Read every entry's metadata into our own structs.
    let archive_info = crate::reader::read_archive_info(&mut archive_file)?;

    // 3. Ensure output directory exists and run ALL v0.1 validation checks first.
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Validating,
    });
    if !output_dir.exists() {
        fs::create_dir_all(output_dir)?;
    }
    let canonical_output = fs::canonicalize(output_dir)?;
    let validated = validate::validate_archive(&archive_info, &canonical_output)?;

    // 4. Sort validated entries from highest `header_offset` to lowest.
    let mut ordered: Vec<&ValidatedEntry<'_>> = validated.iter().collect();
    ordered.sort_by(|a, b| b.entry.header_offset.cmp(&a.entry.header_offset));
    let entries_desc: Vec<&ZipEntry> = ordered.iter().map(|v| v.entry).collect();

    // 5. Simulate free-space requirements across the entire run.
    let canonical_zip = fs::canonicalize(zip_path)?;
    let journal_raw_bytes =
        journal::estimate_journal_bytes(&canonical_zip, &canonical_output, &archive_info)?;
    let zip_dir = parent_or_current_dir(&canonical_zip);

    let (same_volume, out_avail, out_cluster, jrn_avail, jrn_cluster) =
        if let Some(vals) = free_space_override {
            vals
        } else {
            let same = are_same_volume(zip_dir, &canonical_output)?;
            let out_info = query_volume_space(&canonical_output)?;
            let jrn_info = if same {
                out_info
            } else {
                query_volume_space(zip_dir)?
            };
            (
                same,
                out_info.free_bytes,
                out_info.cluster_size,
                jrn_info.free_bytes,
                jrn_info.cluster_size,
            )
        };

    let plan = calculate_shrink_space_with_punching(
        archive_info.file_len,
        &entries_desc,
        journal_raw_bytes,
        same_volume,
        out_cluster,
        jrn_cluster,
        punch_stored,
    )?;

    let has_deflate = entries_desc
        .iter()
        .any(|e| !e.is_dir && e.method == CompressionMethod::Deflate);

    if out_avail < plan.required_output_bytes {
        let mut loc = canonical_output.display().to_string();
        if punch_stored && has_deflate {
            loc.push_str(
                " (note: Deflate entries cannot be hole-punched and require full extracted space)",
            );
        }
        return Err(ExtractorError::InsufficientSpace {
            location: loc,
            required: plan.required_output_bytes,
            available: out_avail,
        });
    }
    if !plan.same_volume && jrn_avail < plan.required_journal_bytes {
        return Err(ExtractorError::InsufficientSpace {
            location: zip_dir.display().to_string(),
            required: plan.required_journal_bytes,
            available: jrn_avail,
        });
    }

    // 5b. Before ANY hole punching, verify every Stored entry's CRC32 directly from the ZIP.
    if punch_stored {
        hooks.emit(ProgressEvent::PhaseChanged {
            phase: RunPhase::PreVerifyingCrc,
        });
        for item in &ordered {
            if !item.entry.is_dir && item.entry.method == CompressionMethod::Stored {
                if hooks.is_stopped() {
                    hooks.emit(ProgressEvent::PhaseChanged {
                        phase: RunPhase::Stopped,
                    });
                    return Err(ExtractorError::Cancelled);
                }
                extract::verify_stored_entry_crc_in_zip_with_hooks(
                    &mut archive_file,
                    item.entry,
                    hooks,
                )?;
            }
        }
    }

    if hooks.is_stopped() {
        hooks.emit(ProgressEvent::PhaseChanged {
            phase: RunPhase::Stopped,
        });
        return Err(ExtractorError::Cancelled);
    }

    // 6. Create and sync the journal next to the ZIP BEFORE touching the ZIP file.
    let mut journal_writer =
        JournalWriter::create(&canonical_zip, &canonical_output, &archive_info)?;

    // 7. Process entries from highest `header_offset` to lowest.
    run_shrink_loop(
        &mut archive_file,
        &archive_info,
        &ordered,
        &mut journal_writer,
        punch_stored,
        hooks,
    )
}

fn run_shrink_loop(
    archive_file: &mut File,
    archive_info: &ArchiveInfo,
    ordered: &[&ValidatedEntry<'_>],
    journal_writer: &mut JournalWriter,
    punch_stored: bool,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    let total = ordered.len();
    let total_bytes_total: u64 = ordered
        .iter()
        .filter(|e| !e.entry.is_dir)
        .map(|e| e.entry.uncompressed_size)
        .sum();
    let mut files_extracted = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written = 0u64;
    let mut current_zip_len = archive_info.file_len;
    let mut any_truncated = false;

    let wrap_err = |err: ExtractorError, truncated: bool, zip_len: u64, jpath: &Path| {
        if truncated {
            ExtractorError::ShrinkPartialFailure {
                journal_path: jpath.to_path_buf(),
                current_zip_len: zip_len,
                cause: Box::new(err),
            }
        } else {
            err
        }
    };

    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Extracting,
    });

    for (pos, item) in ordered.iter().enumerate() {
        // Safe stop point between entries.
        if hooks.is_stopped() {
            hooks.emit(ProgressEvent::PhaseChanged {
                phase: RunPhase::Stopped,
            });
            return Err(wrap_err(
                ExtractorError::Cancelled,
                any_truncated,
                current_zip_len,
                journal_writer.path(),
            ));
        }

        let entry = item.entry;
        let method = match entry.method {
            CompressionMethod::Stored => "stored",
            CompressionMethod::Deflate => "deflate",
            CompressionMethod::Unsupported(_) => "unsupported",
        }
        .to_string();

        hooks.emit(ProgressEvent::EntryStarted {
            index: pos + 1,
            total,
            name: entry.name.clone(),
            size: entry.uncompressed_size,
            method,
        });

        // Extract and finalize with MOVEFILE_WRITE_THROUGH (never overwriting).
        // On any error, return immediately without truncating the ZIP further.
        let written = if entry.is_dir {
            if !item.target_path.exists() {
                if let Err(err) = fs::create_dir_all(&item.target_path) {
                    return Err(wrap_err(
                        ExtractorError::Io(err),
                        any_truncated,
                        current_zip_len,
                        journal_writer.path(),
                    ));
                }
                dirs_created += 1;
            }
            0
        } else {
            let res = if punch_stored && entry.method == CompressionMethod::Stored {
                extract::extract_stored_chunked_with_punching_and_hooks(
                    archive_file,
                    item,
                    journal_writer,
                    None,
                    bytes_written,
                    total_bytes_total,
                    current_zip_len,
                    hooks,
                )
            } else {
                extract::extract_single_file_with_options_and_hooks(
                    archive_file,
                    item,
                    true,
                    bytes_written,
                    total_bytes_total,
                    current_zip_len,
                    hooks,
                )
            };
            let n = match res {
                Ok(n) => n,
                Err(err) => {
                    return Err(wrap_err(
                        err,
                        any_truncated,
                        current_zip_len,
                        journal_writer.path(),
                    ));
                }
            };
            files_extracted += 1;
            bytes_written = bytes_written.checked_add(n).ok_or_else(|| {
                wrap_err(
                    ExtractorError::IntegerOverflow {
                        context: "total extracted bytes in shrink mode".to_string(),
                    },
                    any_truncated,
                    current_zip_len,
                    journal_writer.path(),
                )
            })?;
            n
        };

        // CRITICAL: Never check `stop_flag` between finalize -> record_extracted -> set_len -> record_truncated!
        journal_writer
            .record_extracted(entry.index, entry.header_offset, written)
            .map_err(|err| wrap_err(err, any_truncated, current_zip_len, journal_writer.path()))?;

        hooks.emit(ProgressEvent::PhaseChanged {
            phase: RunPhase::Truncating,
        });

        // Truncate the ZIP strictly down to this entry's header_offset and sync.
        if let Err(err) = archive_file.set_len(entry.header_offset) {
            return Err(wrap_err(
                ExtractorError::Io(err),
                any_truncated,
                current_zip_len,
                journal_writer.path(),
            ));
        }
        if let Err(err) = archive_file.sync_all() {
            return Err(wrap_err(
                ExtractorError::Io(err),
                true,
                entry.header_offset,
                journal_writer.path(),
            ));
        }
        current_zip_len = entry.header_offset;
        any_truncated = true;

        // Record truncation completion and sync.
        if let Err(err) = journal_writer.record_truncated(entry.index, current_zip_len) {
            return Err(wrap_err(
                err,
                any_truncated,
                current_zip_len,
                journal_writer.path(),
            ));
        }

        hooks.emit(ProgressEvent::EntryCompleted {
            index: pos + 1,
            total,
            name: entry.name.clone(),
            zip_len_remaining: current_zip_len,
        });
    }

    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Done,
    });

    Ok(ShrinkSummary {
        files_extracted,
        dirs_created,
        bytes_written,
        original_zip_bytes: archive_info.file_len,
        final_zip_bytes: current_zip_len,
        journal_path: journal_writer.path().to_path_buf(),
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct VolumeSpace {
    pub(crate) free_bytes: u64,
    pub(crate) cluster_size: u64,
}

#[cfg(windows)]
pub(crate) fn query_volume_space(dir: &Path) -> Result<VolumeSpace> {
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;

        fn GetDiskFreeSpaceW(
            lp_root_path_name: *const u16,
            lp_sectors_per_cluster: *mut u32,
            lp_bytes_per_sector: *mut u32,
            lp_number_of_free_clusters: *mut u32,
            lp_total_number_of_clusters: *mut u32,
        ) -> i32;
    }

    let wide = extract::to_extended_length_wide(dir)?;

    let mut free_available = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }

    let root = volume_root_wide(&wide)?;
    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    let mut free_clusters = 0u32;
    let mut total_clusters = 0u32;
    let ok_cluster = unsafe {
        GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors_per_cluster,
            &mut bytes_per_sector,
            &mut free_clusters,
            &mut total_clusters,
        )
    };
    let cluster_size = if ok_cluster != 0 {
        (sectors_per_cluster as u64)
            .saturating_mul(bytes_per_sector as u64)
            .max(1)
    } else {
        4096
    };

    Ok(VolumeSpace {
        free_bytes: free_available,
        cluster_size,
    })
}

#[cfg(windows)]
fn volume_root_wide(extended_dir_wide: &[u16]) -> Result<Vec<u16>> {
    extern "system" {
        fn GetVolumePathNameW(
            lpsz_file_name: *const u16,
            lpsz_volume_path_name: *mut u16,
            cch_buffer_length: u32,
        ) -> i32;
    }

    let mut buf = vec![0u16; extended_dir_wide.len().max(260) + 16];
    let ok = unsafe {
        GetVolumePathNameW(
            extended_dir_wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    };
    if ok == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    buf.truncate(nul + 1);
    Ok(buf)
}

#[cfg(windows)]
pub(crate) fn are_same_volume(dir_a: &Path, dir_b: &Path) -> Result<bool> {
    let a = extract::to_extended_length_wide(dir_a)?;
    let b = extract::to_extended_length_wide(dir_b)?;
    let root_a = volume_root_wide(&a)?;
    let root_b = volume_root_wide(&b)?;
    let s_a = String::from_utf16_lossy(&root_a[..root_a.len().saturating_sub(1)]).to_ascii_uppercase();
    let s_b = String::from_utf16_lossy(&root_b[..root_b.len().saturating_sub(1)]).to_ascii_uppercase();
    Ok(s_a == s_b)
}

#[cfg(not(windows))]
pub(crate) fn query_volume_space(_dir: &Path) -> Result<VolumeSpace> {
    Ok(VolumeSpace {
        free_bytes: u64::MAX,
        cluster_size: 4096,
    })
}

#[cfg(not(windows))]
pub(crate) fn are_same_volume(_dir_a: &Path, _dir_b: &Path) -> Result<bool> {
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::CompressionMethod;

    fn make_entry(index: usize, comp: u64, uncomp: u64, header_offset: u64) -> ZipEntry {
        ZipEntry {
            index,
            name: format!("f{index}.bin"),
            is_dir: false,
            general_purpose_flags: 0,
            external_file_attributes: 0,
            version_made_by: 20,
            method: CompressionMethod::Deflate,
            crc32: 0,
            compressed_size: comp,
            uncompressed_size: uncomp,
            header_offset,
            data_offset: header_offset + 40,
        }
    }

    #[test]
    fn confirmation_requires_exact_yes() {
        assert!(is_confirmed("YES"));
        assert!(is_confirmed("YES\n"));
        assert!(is_confirmed("YES\r\n"));
        assert!(!is_confirmed("yes"));
        assert!(!is_confirmed("Yes"));
        assert!(!is_confirmed(" YES"));
        assert!(!is_confirmed("YES "));
        assert!(!is_confirmed("y"));
        assert!(!is_confirmed(""));
    }

    #[test]
    fn space_simulation_catches_highly_compressible_same_volume_run() {
        // 4 files, each only 10 KB compressed, but 500 KB uncompressed (2 MB total!).
        // A naive "largest single file" check would only ask for 500 KB.
        let e0 = make_entry(0, 10_000, 500_000, 0);
        let e1 = make_entry(1, 10_000, 500_000, 10_100);
        let e2 = make_entry(2, 10_000, 500_000, 20_200);
        let e3 = make_entry(3, 10_000, 500_000, 30_300);
        let entries_desc = vec![&e3, &e2, &e1, &e0];

        let plan = calculate_shrink_space(
            41_000,
            &entries_desc,
            2_000,
            true,
            4096,
            4096,
        )
        .unwrap();

        // Cluster-rounded 500_000 to 4096 = 503_808 per file.
        assert_eq!(round_up_to_cluster(500_000, 4096), 503_808);
        // Peak must be far above a single 500 KB file!
        assert!(plan.peak_bytes > 1_900_000, "peak was {}", plan.peak_bytes);
        assert!(plan.required_output_bytes > plan.peak_bytes + plan.journal_on_disk_bytes);
    }

    #[test]
    fn space_simulation_different_volume_uses_total_extracted_plus_journal() {
        let e0 = make_entry(0, 50_000, 100_000, 0);
        let e1 = make_entry(1, 50_000, 200_000, 50_100);
        let entries_desc = vec![&e1, &e0];

        let plan = calculate_shrink_space(
            101_000,
            &entries_desc,
            1_500,
            false,
            4096,
            4096,
        )
        .unwrap();

        let expected_total =
            round_up_to_cluster(100_000, 4096) + round_up_to_cluster(200_000, 4096);
        assert_eq!(plan.peak_bytes, expected_total);
        assert!(plan.required_output_bytes > expected_total);
        assert!(plan.required_journal_bytes >= 4096);
    }

    #[test]
    fn parent_or_current_dir_treats_empty_parent_as_dot() {
        assert_eq!(parent_or_current_dir(Path::new("archive.zip")), Path::new("."));
        assert_eq!(parent_or_current_dir(Path::new("")), Path::new("."));
        assert_eq!(
            parent_or_current_dir(Path::new("folder/archive.zip")),
            Path::new("folder")
        );
    }
}
