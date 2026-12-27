//! Append-only JSON Lines journal written next to the ZIP during `--shrink`.
//!
//! Before modifying a single byte of the source ZIP, we write the archive header
//! and every entry's full metadata into `<zip>.zipeater.journal` and sync it to
//! disk. As each entry is extracted and truncated, we append small progress
//! lines and sync again.
//!
//! When reading a journal back, a half-written final line (e.g. from a sudden
//! power loss) is safely ignored.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::entry::{ArchiveInfo, CompressionMethod, ZipEntry};
use crate::error::{ExtractorError, Result};

/// Current journal format version.
pub const JOURNAL_VERSION: u32 = 1;

/// Filename suffix appended to a ZIP path to form its journal path.
pub const JOURNAL_SUFFIX: &str = ".zipeater.journal";

/// Serializable copy of a [`ZipEntry`] stored in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipEntryRecord {
    pub index: usize,
    pub name: String,
    pub is_dir: bool,
    pub general_purpose_flags: u16,
    pub external_file_attributes: u32,
    pub version_made_by: u16,
    pub method_raw: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub header_offset: u64,
    pub data_offset: u64,
}

impl From<&ZipEntry> for ZipEntryRecord {
    fn from(entry: &ZipEntry) -> Self {
        Self {
            index: entry.index,
            name: entry.name.clone(),
            is_dir: entry.is_dir,
            general_purpose_flags: entry.general_purpose_flags,
            external_file_attributes: entry.external_file_attributes,
            version_made_by: entry.version_made_by,
            method_raw: entry.method.as_raw(),
            crc32: entry.crc32,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            header_offset: entry.header_offset,
            data_offset: entry.data_offset,
        }
    }
}

impl ZipEntryRecord {
    /// Convert back to a [`ZipEntry`].
    pub fn to_zip_entry(&self) -> ZipEntry {
        ZipEntry {
            index: self.index,
            name: self.name.clone(),
            is_dir: self.is_dir,
            general_purpose_flags: self.general_purpose_flags,
            external_file_attributes: self.external_file_attributes,
            version_made_by: self.version_made_by,
            method: CompressionMethod::from_raw(self.method_raw),
            crc32: self.crc32,
            compressed_size: self.compressed_size,
            uncompressed_size: self.uncompressed_size,
            header_offset: self.header_offset,
            data_offset: self.data_offset,
        }
    }
}

/// One JSON line in `<zip>.zipeater.journal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalRecord {
    Header {
        version: u32,
        zip_path: String,
        output_dir: String,
        original_file_len: u64,
        is_zip64: bool,
        central_dir_offset: u64,
        central_dir_size: u64,
        entry_count: usize,
    },
    Entry(ZipEntryRecord),
    Extracted {
        index: usize,
        header_offset: u64,
        bytes_written: u64,
    },
    Truncated {
        index: usize,
        new_zip_len: u64,
    },
    ChunkWritten {
        index: usize,
        temp_file_name: String,
        bytes_written: u64,
        crc_state: u32,
        punched_up_to: u64,
    },
    ChunkPunched {
        index: usize,
        punched_up_to: u64,
    },
}

/// Return the journal path placed next to `zip_path`: `<zip_path>.zipeater.journal`.
pub fn journal_path_for(zip_path: &Path) -> PathBuf {
    let mut name = OsString::from(zip_path.as_os_str());
    name.push(JOURNAL_SUFFIX);
    PathBuf::from(name)
}

/// Resolve the ZIP path from the journal's own filename by stripping `.zipeater.journal`.
pub fn zip_path_from_journal_path(journal_path: &Path) -> Result<PathBuf> {
    let file_name = journal_path
        .file_name()
        .ok_or_else(|| ExtractorError::InvalidJournal("Journal path has no file name".to_string()))?;
    let name_str = file_name.to_str().ok_or_else(|| {
        ExtractorError::InvalidJournal("Journal file name is not valid UTF-8".to_string())
    })?;
    let zip_name = name_str.strip_suffix(JOURNAL_SUFFIX).ok_or_else(|| {
        ExtractorError::InvalidJournal(format!(
            "Journal filename '{name_str}' must end with '{JOURNAL_SUFFIX}'"
        ))
    })?;
    if zip_name.is_empty() {
        return Err(ExtractorError::InvalidJournal(
            "Journal filename does not contain a ZIP filename before '.zipeater.journal'"
                .to_string(),
        ));
    }

    let parent = match journal_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Ok(parent.join(zip_name))
}

/// Build the initial `Header` + `Entry` records for `archive`.
fn build_initial_records(
    zip_path: &Path,
    output_dir: &Path,
    archive: &ArchiveInfo,
) -> Vec<JournalRecord> {
    let mut records = Vec::with_capacity(archive.entries.len() + 1);
    records.push(JournalRecord::Header {
        version: JOURNAL_VERSION,
        zip_path: zip_path.to_string_lossy().into_owned(),
        output_dir: output_dir.to_string_lossy().into_owned(),
        original_file_len: archive.file_len,
        is_zip64: archive.is_zip64,
        central_dir_offset: archive.central_dir_offset,
        central_dir_size: archive.central_dir_size,
        entry_count: archive.entries.len(),
    });
    for entry in &archive.entries {
        records.push(JournalRecord::Entry(ZipEntryRecord::from(entry)));
    }
    records
}

/// Estimate the final byte size of the journal (initial records + progress lines).
pub fn estimate_journal_bytes(
    zip_path: &Path,
    output_dir: &Path,
    archive: &ArchiveInfo,
) -> Result<u64> {
    let mut total = 0u64;
    for record in build_initial_records(zip_path, output_dir, archive) {
        let line = serde_json::to_string(&record)
            .map_err(|err| ExtractorError::InvalidJournal(err.to_string()))?;
        total = total
            .checked_add((line.len() + 1) as u64)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: "journal size estimate".to_string(),
            })?;
    }

    // Reserve generous room for the worst-case `extracted` + `truncated` JSON lines per entry.
    let progress_per_entry = 180u64;
    let progress_total = (archive.entries.len() as u64)
        .checked_mul(progress_per_entry)
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: "journal progress estimate".to_string(),
        })?;
    total
        .checked_add(progress_total)
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: "total journal size estimate".to_string(),
        })
}

/// Append-only journal writer that refuses to overwrite an existing journal file.
pub struct JournalWriter {
    path: PathBuf,
    file: File,
}

impl JournalWriter {
    /// Create a brand-new journal next to `zip_path`, write all archive and entry
    /// metadata, and flush + sync to disk before returning.
    pub fn create(zip_path: &Path, output_dir: &Path, archive: &ArchiveInfo) -> Result<Self> {
        let path = journal_path_for(zip_path);
        let file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                return Err(ExtractorError::JournalAlreadyExists { path });
            }
            Err(err) => return Err(ExtractorError::Io(err)),
        };

        let mut writer = Self { path, file };
        for record in build_initial_records(zip_path, output_dir, archive) {
            writer.write_record_no_sync(&record)?;
        }
        writer.file.flush()?;
        writer.file.sync_all()?;
        Ok(writer)
    }

    /// Open an existing journal exclusively for appending during `--resume`.
    ///
    /// If the journal has a half-written trailing line past `valid_prefix_len`,
    /// it is truncated and synced BEFORE any new records are appended.
    pub fn open_for_append(path: &Path, valid_prefix_len: u64) -> Result<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        let mut file = opts.open(path)?;

        let current_len = file.metadata()?.len();
        if valid_prefix_len > current_len {
            return Err(ExtractorError::InvalidJournal(format!(
                "valid_prefix_len ({valid_prefix_len}) exceeds journal length ({current_len})"
            )));
        }
        if valid_prefix_len < current_len {
            file.set_len(valid_prefix_len)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::End(0))?;

        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    /// Path of the journal file on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append an `extracted` progress record and flush + sync to disk.
    pub fn record_extracted(
        &mut self,
        index: usize,
        header_offset: u64,
        bytes_written: u64,
    ) -> Result<()> {
        self.append_and_sync(&JournalRecord::Extracted {
            index,
            header_offset,
            bytes_written,
        })
    }

    /// Append a `truncated` progress record and flush + sync to disk.
    pub fn record_truncated(&mut self, index: usize, new_zip_len: u64) -> Result<()> {
        self.append_and_sync(&JournalRecord::Truncated { index, new_zip_len })
    }

    /// Append a `chunk_written` checkpoint for a huge Stored entry and flush + sync to disk.
    pub fn record_chunk_written(
        &mut self,
        index: usize,
        temp_file_name: &str,
        bytes_written: u64,
        crc_state: u32,
        punched_up_to: u64,
    ) -> Result<()> {
        self.append_and_sync(&JournalRecord::ChunkWritten {
            index,
            temp_file_name: temp_file_name.to_string(),
            bytes_written,
            crc_state,
            punched_up_to,
        })
    }

    /// Append a `chunk_punched` progress record after `FSCTL_SET_ZERO_DATA` and sync.
    pub fn record_chunk_punched(&mut self, index: usize, punched_up_to: u64) -> Result<()> {
        self.append_and_sync(&JournalRecord::ChunkPunched {
            index,
            punched_up_to,
        })
    }

    fn write_record_no_sync(&mut self, record: &JournalRecord) -> Result<()> {
        let mut line = serde_json::to_string(record)
            .map_err(|err| ExtractorError::InvalidJournal(err.to_string()))?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        Ok(())
    }

    fn append_and_sync(&mut self, record: &JournalRecord) -> Result<()> {
        self.write_record_no_sync(record)?;
        self.file.flush()?;
        self.file.sync_all()?;
        Ok(())
    }
}

/// Result of reading a journal along with the exact byte length of its valid prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedJournal {
    pub records: Vec<JournalRecord>,
    /// Exact byte offset right after the last valid record (including newline if present).
    pub valid_prefix_len: u64,
    /// True if a half-written/corrupted final line was ignored at EOF.
    pub had_trailing_partial: bool,
}

/// Read all valid records from a journal file and return the exact valid prefix byte offset.
///
/// If the **last** non-empty line is truncated / invalid JSON (for example,
/// because power was lost mid-write), it is safely ignored and excluded from
/// `valid_prefix_len` so `--resume` can cut it off before appending.
/// Corruption on any earlier line returns [`ExtractorError::InvalidJournal`].
pub fn read_journal_with_offset(path: &Path) -> Result<ParsedJournal> {
    let raw = std::fs::read(path)?;

    // Split into (start_offset, end_offset_including_newline, slice_without_crlf) entries.
    let mut non_empty_lines: Vec<(usize, usize, &[u8])> = Vec::new();
    let mut offset = 0usize;
    while offset < raw.len() {
        let rel_nl = raw[offset..].iter().position(|&b| b == b'\n');
        let (line_end_no_nl, next_offset) = match rel_nl {
            Some(pos) => (offset + pos, offset + pos + 1),
            None => (raw.len(), raw.len()),
        };
        let mut content = &raw[offset..line_end_no_nl];
        if let Some(stripped) = content.strip_suffix(b"\r") {
            content = stripped;
        }
        if !content.iter().all(|b| b.is_ascii_whitespace()) {
            non_empty_lines.push((offset, next_offset, content));
        }
        offset = next_offset;
    }

    let mut records = Vec::with_capacity(non_empty_lines.len());
    let mut valid_prefix_len = 0u64;
    let mut had_trailing_partial = false;

    for (i, &(_, next_offset, content)) in non_empty_lines.iter().enumerate() {
        let is_last = i + 1 == non_empty_lines.len();
        let line_str = match std::str::from_utf8(content) {
            Ok(s) => s.trim(),
            Err(_) if is_last => {
                had_trailing_partial = true;
                break;
            }
            Err(err) => {
                return Err(ExtractorError::InvalidJournal(format!(
                    "Invalid UTF-8 on line {}: {err}",
                    i + 1
                )));
            }
        };

        match serde_json::from_str::<JournalRecord>(line_str) {
            Ok(record) => {
                records.push(record);
                valid_prefix_len = next_offset as u64;
            }
            Err(_) if is_last => {
                had_trailing_partial = true;
                break;
            }
            Err(err) => {
                return Err(ExtractorError::InvalidJournal(format!(
                    "Malformed record on line {}: {err}",
                    i + 1
                )));
            }
        }
    }

    Ok(ParsedJournal {
        records,
        valid_prefix_len,
        had_trailing_partial,
    })
}

/// Read all valid records from a journal file.
///
/// If the **last** non-empty line is truncated / invalid JSON (for example,
/// because power was lost mid-write), it is safely ignored. Corruption on any
/// earlier line returns [`ExtractorError::InvalidJournal`].
pub fn read_journal(path: &Path) -> Result<Vec<JournalRecord>> {
    Ok(read_journal_with_offset(path)?.records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::ZipEntry;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static JOURNAL_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_zip_path(label: &str) -> PathBuf {
        let id = JOURNAL_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "zipeater_journal_test_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("sample.zip")
    }

    fn sample_archive() -> ArchiveInfo {
        ArchiveInfo {
            file_len: 100,
            is_zip64: false,
            central_dir_offset: 60,
            central_dir_size: 18,
            entries: vec![ZipEntry {
                index: 0,
                name: "سلام/🎉_اردو.txt".to_string(),
                is_dir: false,
                general_purpose_flags: 0,
                external_file_attributes: 0,
                version_made_by: 20,
                method: CompressionMethod::Deflate,
                crc32: 0x1234_5678,
                compressed_size: 12,
                uncompressed_size: 40,
                header_offset: 0,
                data_offset: 48,
            }],
        }
    }

    #[test]
    fn journal_ignores_half_written_last_line_and_preserves_unicode() {
        let zip_path = temp_zip_path("half_line");
        let dir = zip_path.parent().unwrap().to_path_buf();
        let out_dir = dir.join("out");
        let archive = sample_archive();

        let mut writer = JournalWriter::create(&zip_path, &out_dir, &archive).unwrap();
        writer.record_extracted(0, 0, 40).unwrap();
        let jpath = writer.path().to_path_buf();
        drop(writer);

        // Append a half-written final JSON line.
        let mut f = OpenOptions::new().append(true).open(&jpath).unwrap();
        f.write_all(br#"{"type":"truncated","index":0,"new_zip"#).unwrap();
        f.flush().unwrap();

        let records = read_journal(&jpath).expect("should ignore half-written last line");
        assert_eq!(records.len(), 3);
        match &records[1] {
            JournalRecord::Entry(e) => assert_eq!(e.name, "سلام/🎉_اردو.txt"),
            other => panic!("expected Entry record, got {other:?}"),
        }
        assert!(matches!(records[2], JournalRecord::Extracted { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_rejects_corrupted_middle_line() {
        let zip_path = temp_zip_path("bad_mid");
        let dir = zip_path.parent().unwrap().to_path_buf();
        let out_dir = dir.join("out");
        let archive = sample_archive();

        let writer = JournalWriter::create(&zip_path, &out_dir, &archive).unwrap();
        let jpath = writer.path().to_path_buf();
        drop(writer);

        let mut f = OpenOptions::new().append(true).open(&jpath).unwrap();
        f.write_all(b"{corrupt json\n").unwrap();
        f.write_all(br#"{"type":"truncated","index":0,"new_zip_len":0}"#).unwrap();
        f.write_all(b"\n").unwrap();

        let err = read_journal(&jpath).unwrap_err();
        assert!(matches!(err, ExtractorError::InvalidJournal(_)));

        let _ = fs::remove_dir_all(&dir);
    }
}
