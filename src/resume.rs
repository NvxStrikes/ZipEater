//! Crash recovery for `--shrink` via `--resume <journal>`.
//!
//! Safety guarantees in v0.3:
//! - Resolves the ZIP path strictly from the journal filename (stripping `.zipeater.journal`).
//! - Never trusts the journal alone: checks the real ZIP length, every remaining
//!   Local File Header, and every file already present on disk.
//! - Rejects journals whose `extracted` or `truncated` records are not a gapless
//!   prefix of descending `header_offset` order.
//! - If the journal is incomplete and the source ZIP is untouched, tells the user
//!   it is safe to start over.
//! - If a file already exists on disk without being logged, accepts it ONLY if
//!   both its byte size and CRC32 match the journal; otherwise stops without overwriting.
//! - Deletes only leftover `.tmp` files matching ZipEater's exact pattern
//!   (`.zip_extract_<digits>_<digits>.tmp`).
//! - Redoes the free-space simulation for the remaining entries.
//! - Cuts off any half-written trailing line in the journal BEFORE appending.
//! - Opens both ZIP and journal with exclusive access (`share_mode(0)` on Windows).

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use crate::entry::{ArchiveInfo, CompressionMethod, ZipEntry};
use crate::error::{ExtractorError, Result};
use crate::extract::{self, ChunkResumeState};
use crate::journal::{self, JournalRecord, JournalWriter, JOURNAL_VERSION};
use crate::progress::{ProgressEvent, RunHooks, RunPhase};
use crate::reader;
use crate::shrink::{self, ShrinkSummary};
use crate::validate::{self, ValidatedEntry};

/// Preview shown to the user before asking for exact `YES` confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePreview {
    pub journal_path: PathBuf,
    pub zip_path: PathBuf,
    pub output_dir: PathBuf,
    pub total_entries: usize,
    pub remaining_entries: usize,
}

/// Parsed, validated state of a journal ready to resume.
struct ResumeState {
    zip_path: PathBuf,
    output_dir: PathBuf,
    original_file_len: u64,
    archive_info: ArchiveInfo,
    valid_prefix_len: u64,
    num_extracted: usize,
    num_truncated: usize,
    active_chunk: Option<(usize, ChunkResumeState)>,
}

/// Inspect a journal without modifying anything so the CLI can display the
/// ZIP path, output folder, and remaining count before asking for `YES`.
pub fn inspect_resume(journal_path: &Path) -> Result<ResumePreview> {
    let zip_path = journal::zip_path_from_journal_path(journal_path)?;
    let parsed = journal::read_journal_with_offset(journal_path)?;
    let state = parse_and_check_state(journal_path, &zip_path, parsed.records, parsed.valid_prefix_len)?;
    let remaining_entries = state.archive_info.entries.len().saturating_sub(state.num_truncated);

    Ok(ResumePreview {
        journal_path: journal_path.to_path_buf(),
        zip_path: state.zip_path,
        output_dir: state.output_dir,
        total_entries: state.archive_info.entries.len(),
        remaining_entries,
    })
}

/// Resume an interrupted `--shrink` run from its journal file.
///
/// Caller must have already confirmed the user typed exact `YES`.
pub fn resume_zip(journal_path: &Path) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    resume_zip_internal(journal_path, None, &mut hooks)
}

/// Resume an interrupted `--shrink` run with progress and safe-stop hooks.
pub fn resume_zip_with_hooks(
    journal_path: &Path,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    resume_zip_internal(journal_path, None, hooks)
}

/// Internal entry point allowing tests to inject simulated free space.
pub fn resume_zip_with_free_space_override(
    journal_path: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
) -> Result<ShrinkSummary> {
    let mut hooks = RunHooks::none();
    resume_zip_internal(journal_path, free_space_override, &mut hooks)
}

fn resume_zip_internal(
    journal_path: &Path,
    free_space_override: Option<(bool, u64, u64, u64, u64)>,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Resuming,
    });
    let zip_path = journal::zip_path_from_journal_path(journal_path)?;
    let parsed = journal::read_journal_with_offset(journal_path)?;
    let state =
        parse_and_check_state(journal_path, &zip_path, parsed.records, parsed.valid_prefix_len)?;

    // Open the ZIP exclusively (share_mode(0) on Windows).
    let mut archive_file = shrink::open_exclusive(&state.zip_path)?;
    let actual_zip_len = archive_file.metadata()?.len();

    // Ensure output directory exists and validate all entries against it.
    if !state.output_dir.exists() {
        fs::create_dir_all(&state.output_dir)?;
    }
    let canonical_output = fs::canonicalize(&state.output_dir)?;
    let validated =
        validate::validate_archive_with_options(&state.archive_info, &canonical_output, false)?;

    // Sort strictly from highest `header_offset` to lowest.
    let mut ordered: Vec<&ValidatedEntry<'_>> = validated.iter().collect();
    ordered.sort_by(|a, b| b.entry.header_offset.cmp(&a.entry.header_offset));

    // Verify real ZIP length matches journal state (allowing the exact crash window
    // between `set_len(header_offset)` and logging `truncated`).
    let expected_len = if state.num_truncated > 0 {
        ordered[state.num_truncated - 1].entry.header_offset
    } else {
        state.original_file_len
    };
    let in_post_truncate_window = state.num_extracted == state.num_truncated + 1
        && actual_zip_len == ordered[state.num_truncated].entry.header_offset;

    if actual_zip_len != expected_len && !in_post_truncate_window {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Real ZIP length ({actual_zip_len}) does not match journal state (expected {expected_len})"
        )));
    }

    // Re-check Local File Headers for every entry still inside the real ZIP.
    for item in &ordered {
        if item.entry.header_offset < actual_zip_len {
            reader::verify_local_header_matches(&mut archive_file, actual_zip_len, item.entry)?;
        }
    }

    // Clean up only ZipEater's own leftover `.tmp` files in target parent directories,
    // NEVER deleting the active partial file referenced by a chunk checkpoint.
    let protected_temp = state
        .active_chunk
        .as_ref()
        .map(|(_, cp)| cp.temp_file_name.as_str());
    cleanup_zipeater_temp_files(&ordered, protected_temp)?;

    // Decide which entries actually still need disk space for extraction.
    let mut entries_needing_extraction: Vec<&ZipEntry> = Vec::new();
    for item in &ordered[state.num_extracted..] {
        if !item.target_path.exists() {
            let data_end = item.entry.data_end().ok_or_else(|| ExtractorError::IntegerOverflow {
                context: format!("payload end for '{}'", item.entry.name),
            })?;
            if data_end > actual_zip_len {
                return Err(ExtractorError::ResumeMismatch(format!(
                    "Entry '{}' data is missing from ZIP ({} > {})",
                    item.entry.name, data_end, actual_zip_len
                )));
            }
            entries_needing_extraction.push(item.entry);
        }
    }

    // Redo the free-space simulation for the remaining entries.
    let zip_dir = shrink::parent_or_current_dir(&state.zip_path);
    let journal_overhead = (ordered.len().saturating_sub(state.num_truncated) as u64)
        .saturating_mul(180);
    let (same_volume, out_avail, out_cluster, jrn_avail, jrn_cluster) =
        if let Some(vals) = free_space_override {
            vals
        } else {
            let same = shrink::are_same_volume(zip_dir, &canonical_output)?;
            let out_info = shrink::query_volume_space(&canonical_output)?;
            let jrn_info = if same {
                out_info
            } else {
                shrink::query_volume_space(zip_dir)?
            };
            (
                same,
                out_info.free_bytes,
                out_info.cluster_size,
                jrn_info.free_bytes,
                jrn_info.cluster_size,
            )
        };

    let plan = shrink::calculate_shrink_space(
        actual_zip_len,
        &entries_needing_extraction,
        journal_overhead,
        same_volume,
        out_cluster,
        jrn_cluster,
    )?;

    if !entries_needing_extraction.is_empty() && out_avail < plan.required_output_bytes {
        return Err(ExtractorError::InsufficientSpace {
            location: canonical_output.display().to_string(),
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

    if hooks.is_stopped() {
        hooks.emit(ProgressEvent::PhaseChanged {
            phase: RunPhase::Stopped,
        });
        return Err(ExtractorError::Cancelled);
    }

    // Open the journal exclusively and truncate any half-written trailing line BEFORE appending.
    let mut journal_writer = JournalWriter::open_for_append(journal_path, state.valid_prefix_len)?;

    run_resume_loop(
        &mut archive_file,
        &ordered,
        &state,
        actual_zip_len,
        &mut journal_writer,
        hooks,
    )
}

fn parse_and_check_state(
    journal_path: &Path,
    zip_path: &Path,
    records: Vec<JournalRecord>,
    valid_prefix_len: u64,
) -> Result<ResumeState> {
    if records.is_empty() {
        return check_incomplete_journal(
            journal_path,
            zip_path,
            None,
            "journal has no complete header line",
        );
    }

    let (version, output_dir_str, original_file_len, is_zip64, cd_offset, cd_size, entry_count) =
        match &records[0] {
            JournalRecord::Header {
                version,
                output_dir,
                original_file_len,
                is_zip64,
                central_dir_offset,
                central_dir_size,
                entry_count,
                ..
            } => (
                *version,
                output_dir.clone(),
                *original_file_len,
                *is_zip64,
                *central_dir_offset,
                *central_dir_size,
                *entry_count,
            ),
            _ => {
                return check_incomplete_journal(
                    journal_path,
                    zip_path,
                    None,
                    "first record in journal is not a header",
                );
            }
        };

    if version != JOURNAL_VERSION {
        return Err(ExtractorError::InvalidJournal(format!(
            "Unsupported journal version {version} (expected {JOURNAL_VERSION})"
        )));
    }

    let mut entries: Vec<ZipEntry> = Vec::new();
    let mut extracted_recs: Vec<(usize, u64)> = Vec::new();
    let mut truncated_recs: Vec<(usize, u64)> = Vec::new();
    let mut chunk_written_recs: Vec<(usize, ChunkResumeState)> = Vec::new();
    let mut chunk_punched_recs: Vec<(usize, u64)> = Vec::new();
    let mut seen_progress = false;

    for rec in records.into_iter().skip(1) {
        match rec {
            JournalRecord::Header { .. } => {
                return Err(ExtractorError::InvalidJournal(
                    "Duplicate header record in journal".to_string(),
                ));
            }
            JournalRecord::Entry(e) => {
                if seen_progress {
                    return Err(ExtractorError::InvalidJournal(
                        "Entry metadata record appeared after progress records".to_string(),
                    ));
                }
                entries.push(e.to_zip_entry());
            }
            JournalRecord::Extracted {
                index,
                header_offset,
                ..
            } => {
                seen_progress = true;
                extracted_recs.push((index, header_offset));
            }
            JournalRecord::Truncated { index, new_zip_len } => {
                seen_progress = true;
                truncated_recs.push((index, new_zip_len));
            }
            JournalRecord::ChunkWritten {
                index,
                temp_file_name,
                bytes_written,
                crc_state,
                punched_up_to,
            } => {
                seen_progress = true;
                chunk_written_recs.push((
                    index,
                    ChunkResumeState {
                        temp_file_name,
                        bytes_written,
                        crc_state,
                        punched_up_to,
                    },
                ));
            }
            JournalRecord::ChunkPunched {
                index,
                punched_up_to,
            } => {
                seen_progress = true;
                chunk_punched_recs.push((index, punched_up_to));
            }
        }
    }

    if entries.len() < entry_count {
        return check_incomplete_journal(
            journal_path,
            zip_path,
            Some(original_file_len),
            &format!("expected {entry_count} entries, found only {}", entries.len()),
        );
    }
    if entries.len() > entry_count {
        return Err(ExtractorError::InvalidJournal(format!(
            "Expected {entry_count} entries, found {}",
            entries.len()
        )));
    }

    // Build descending header_offset order to verify progress records form a gapless prefix.
    let mut ordered_refs: Vec<&ZipEntry> = entries.iter().collect();
    ordered_refs.sort_by(|a, b| b.header_offset.cmp(&a.header_offset));

    for (pos, &(idx, off)) in extracted_recs.iter().enumerate() {
        let Some(expected) = ordered_refs.get(pos) else {
            return Err(ExtractorError::ResumeMismatch(
                "Journal has more extracted records than entries".to_string(),
            ));
        };
        if idx != expected.index || off != expected.header_offset {
            return Err(ExtractorError::ResumeMismatch(format!(
                "Journal extracted records are not a gapless prefix of descending order at position {pos} (got index {idx} offset {off}, expected index {} offset {})",
                expected.index, expected.header_offset
            )));
        }
    }

    for (pos, &(idx, new_len)) in truncated_recs.iter().enumerate() {
        let Some(expected) = ordered_refs.get(pos) else {
            return Err(ExtractorError::ResumeMismatch(
                "Journal has more truncated records than entries".to_string(),
            ));
        };
        if idx != expected.index || new_len != expected.header_offset {
            return Err(ExtractorError::ResumeMismatch(format!(
                "Journal truncated records are not a gapless prefix of descending order at position {pos} (got index {idx} len {new_len}, expected index {} offset {})",
                expected.index, expected.header_offset
            )));
        }
    }

    if truncated_recs.len() > extracted_recs.len() {
        return Err(ExtractorError::ResumeMismatch(
            "Journal has more truncated records than extracted records".to_string(),
        ));
    }
    if extracted_recs.len() - truncated_recs.len() > 1 {
        return Err(ExtractorError::ResumeMismatch(
            "Journal has multiple extracted entries without corresponding truncation records"
                .to_string(),
        ));
    }

    let archive_info = ArchiveInfo {
        file_len: original_file_len,
        is_zip64,
        central_dir_offset: cd_offset,
        central_dir_size: cd_size,
        entries,
    };

    // Determine if the next un-extracted entry has an active chunk checkpoint.
    let active_chunk = {
        let mut active_cp: Option<(usize, ChunkResumeState)> = None;
        if let Some(next_entry) = archive_info
            .entries
            .iter()
            .filter(|e| !extracted_recs.iter().any(|&(idx, _)| idx == e.index))
            .max_by_key(|e| e.header_offset)
        {
            let target_idx = next_entry.index;
            for (idx, cp) in chunk_written_recs {
                if idx == target_idx {
                    active_cp = Some((idx, cp));
                }
            }
            if let Some((idx, ref mut cp)) = active_cp {
                for (p_idx, punched) in chunk_punched_recs {
                    if p_idx == idx && punched > cp.punched_up_to {
                        cp.punched_up_to = punched;
                    }
                }
            }
        }
        active_cp
    };

    Ok(ResumeState {
        zip_path: zip_path.to_path_buf(),
        output_dir: PathBuf::from(output_dir_str),
        original_file_len,
        archive_info,
        valid_prefix_len,
        num_extracted: extracted_recs.len(),
        num_truncated: truncated_recs.len(),
        active_chunk,
    })
}

fn check_incomplete_journal(
    journal_path: &Path,
    zip_path: &Path,
    expected_zip_len: Option<u64>,
    detail: &str,
) -> Result<ResumeState> {
    if let Ok(meta) = fs::metadata(zip_path) {
        let untouched = match expected_zip_len {
            Some(expected) => meta.len() == expected,
            None => true,
        };
        if untouched {
            return Err(ExtractorError::JournalIncompleteSafeToRestart {
                journal_path: journal_path.to_path_buf(),
                zip_path: zip_path.to_path_buf(),
                detail: detail.to_string(),
            });
        }
    }
    Err(ExtractorError::ResumeMismatch(format!(
        "Journal is incomplete ({detail}) and the ZIP does not match an untouched archive"
    )))
}

fn cleanup_zipeater_temp_files(
    ordered: &[&ValidatedEntry<'_>],
    protected_temp: Option<&str>,
) -> Result<()> {
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for item in ordered {
        if let Some(parent) = item.target_path.parent() {
            dirs.insert(parent.to_path_buf());
        }
    }
    for dir in dirs {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            if let Some(name_str) = name.to_str() {
                if protected_temp == Some(name_str) {
                    continue;
                }
                if extract::is_zipeater_temp_file(name_str) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    Ok(())
}

fn run_resume_loop(
    archive_file: &mut File,
    ordered: &[&ValidatedEntry<'_>],
    state: &ResumeState,
    initial_zip_len: u64,
    journal_writer: &mut JournalWriter,
    hooks: &mut RunHooks<'_>,
) -> Result<ShrinkSummary> {
    let total = ordered.len();
    let total_bytes_total: u64 = ordered[state.num_extracted..]
        .iter()
        .filter(|e| !e.entry.is_dir)
        .map(|e| e.entry.uncompressed_size)
        .sum();
    let mut files_extracted = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written = 0u64;
    let mut current_zip_len = initial_zip_len;
    let mut any_truncated = state.num_truncated > 0;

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

    // Handle the exact crash entry where `extracted` was logged, but `truncated` was not.
    if state.num_extracted == state.num_truncated + 1 {
        let item = ordered[state.num_truncated];
        let entry = item.entry;
        verify_on_disk_entry(item).map_err(|err| {
            wrap_err(err, any_truncated, current_zip_len, journal_writer.path())
        })?;

        if current_zip_len > entry.header_offset {
            archive_file.set_len(entry.header_offset).map_err(|err| {
                wrap_err(
                    ExtractorError::Io(err),
                    any_truncated,
                    current_zip_len,
                    journal_writer.path(),
                )
            })?;
            archive_file.sync_all().map_err(|err| {
                wrap_err(
                    ExtractorError::Io(err),
                    true,
                    entry.header_offset,
                    journal_writer.path(),
                )
            })?;
            current_zip_len = entry.header_offset;
            any_truncated = true;
        }

        journal_writer
            .record_truncated(entry.index, current_zip_len)
            .map_err(|err| {
                wrap_err(err, any_truncated, current_zip_len, journal_writer.path())
            })?;
    }

    // Process remaining unlogged entries from highest `header_offset` to lowest.
    hooks.emit(ProgressEvent::PhaseChanged {
        phase: RunPhase::Extracting,
    });

    for (rel_pos, item) in ordered[state.num_extracted..].iter().enumerate() {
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
        let display_idx = state.num_extracted + rel_pos + 1;
        let method = match entry.method {
            CompressionMethod::Stored => "stored",
            CompressionMethod::Deflate => "deflate",
            CompressionMethod::Unsupported(_) => "unsupported",
        }
        .to_string();

        hooks.emit(ProgressEvent::EntryStarted {
            index: display_idx,
            total,
            name: entry.name.clone(),
            size: entry.uncompressed_size,
            method,
        });

        let written = if entry.is_dir {
            match item.target_path.symlink_metadata() {
                Ok(meta) if meta.is_dir() => 0,
                Ok(_) => {
                    return Err(wrap_err(
                        ExtractorError::TargetAlreadyExists {
                            path: item.target_path.clone(),
                        },
                        any_truncated,
                        current_zip_len,
                        journal_writer.path(),
                    ));
                }
                Err(_) => {
                    fs::create_dir_all(&item.target_path).map_err(|err| {
                        wrap_err(
                            ExtractorError::Io(err),
                            any_truncated,
                            current_zip_len,
                            journal_writer.path(),
                        )
                    })?;
                    dirs_created += 1;
                    0
                }
            }
        } else if item.target_path.symlink_metadata().is_ok() {
            // Crash happened after finalizing this file, before logging `extracted`.
            // Accept ONLY if size and CRC32 match exactly; never overwrite!
            let matches = extract::verify_existing_file_crc_and_size(
                &item.target_path,
                entry.uncompressed_size,
                entry.crc32,
            )
            .map_err(|err| {
                wrap_err(err, any_truncated, current_zip_len, journal_writer.path())
            })?;
            if !matches {
                return Err(wrap_err(
                    ExtractorError::ResumeMismatch(format!(
                        "Existing file '{}' does not match journal size/CRC32; refusing to overwrite",
                        item.target_path.display()
                    )),
                    any_truncated,
                    current_zip_len,
                    journal_writer.path(),
                ));
            }
            entry.uncompressed_size
        } else {
            let active_cp = state
                .active_chunk
                .as_ref()
                .filter(|(idx, _)| *idx == entry.index)
                .map(|(_, cp)| cp);

            let res = if let Some(cp) = active_cp {
                let partial_exists = item
                    .target_path
                    .parent()
                    .map(|p| p.join(&cp.temp_file_name).exists())
                    .unwrap_or(false);
                if partial_exists {
                    extract::extract_stored_chunked_with_punching_and_hooks(
                        archive_file,
                        item,
                        journal_writer,
                        Some(cp),
                        bytes_written,
                        total_bytes_total,
                        current_zip_len,
                        hooks,
                    )
                } else {
                    // Partial file is gone — before giving up, check whether the final file
                    // already exists with matching size + CRC32 (crash after rename, before log).
                    Err(ExtractorError::ResumeMismatch(format!(
                        "Partial file '{}' for chunked entry '{}' is missing and final file does not exist",
                        cp.temp_file_name, entry.name
                    )))
                }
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
                        context: "total extracted bytes during resume".to_string(),
                    },
                    any_truncated,
                    current_zip_len,
                    journal_writer.path(),
                )
            })?;
            n
        };

        journal_writer
            .record_extracted(entry.index, entry.header_offset, written)
            .map_err(|err| {
                wrap_err(err, any_truncated, current_zip_len, journal_writer.path())
            })?;

        hooks.emit(ProgressEvent::PhaseChanged {
            phase: RunPhase::Truncating,
        });

        archive_file.set_len(entry.header_offset).map_err(|err| {
            wrap_err(
                ExtractorError::Io(err),
                any_truncated,
                current_zip_len,
                journal_writer.path(),
            )
        })?;
        archive_file.sync_all().map_err(|err| {
            wrap_err(
                ExtractorError::Io(err),
                true,
                entry.header_offset,
                journal_writer.path(),
            )
        })?;
        current_zip_len = entry.header_offset;
        any_truncated = true;

        journal_writer
            .record_truncated(entry.index, current_zip_len)
            .map_err(|err| {
                wrap_err(err, any_truncated, current_zip_len, journal_writer.path())
            })?;

        hooks.emit(ProgressEvent::EntryCompleted {
            index: display_idx,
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
        original_zip_bytes: state.original_file_len,
        final_zip_bytes: current_zip_len,
        journal_path: journal_writer.path().to_path_buf(),
    })
}

fn verify_on_disk_entry(item: &ValidatedEntry<'_>) -> Result<()> {
    let entry = item.entry;
    if entry.is_dir {
        let meta = item.target_path.symlink_metadata().map_err(|_| {
            ExtractorError::ResumeMismatch(format!(
                "Directory '{}' logged as extracted is missing on disk",
                item.target_path.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(ExtractorError::ResumeMismatch(format!(
                "Path '{}' logged as extracted directory is not a directory",
                item.target_path.display()
            )));
        }
        return Ok(());
    }

    let ok = extract::verify_existing_file_crc_and_size(
        &item.target_path,
        entry.uncompressed_size,
        entry.crc32,
    )
    .map_err(|err| {
        ExtractorError::ResumeMismatch(format!(
            "Could not verify extracted file '{}': {err}",
            item.target_path.display()
        ))
    })?;
    if !ok {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Extracted file '{}' is missing or does not match journal size/CRC32",
            item.target_path.display()
        )));
    }
    Ok(())
}
