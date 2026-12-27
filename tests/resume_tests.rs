use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use zipeater::crc::crc32;
use zipeater::entry::ArchiveInfo;
use zipeater::error::ExtractorError;
use zipeater::journal::{self, JournalRecord, JournalWriter};
use zipeater::reader;
use zipeater::resume::{inspect_resume, resume_zip, resume_zip_with_free_space_override};

static RESUME_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let id = RESUME_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "zipeater_resume_test_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct SpecEntry {
    name: String,
    data: Vec<u8>,
    method: u16,
}

impl SpecEntry {
    fn stored(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 0,
        }
    }

    fn deflate(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 8,
        }
    }
}

fn deflate_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_zip(entries: &[SpecEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for spec in entries {
        let local_offset = out.len() as u64;
        let payload = if spec.method == 8 {
            deflate_bytes(&spec.data)
        } else {
            spec.data.clone()
        };
        let crc = crc32(&spec.data);
        let name_bytes = spec.name.as_bytes();

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&spec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&spec.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(local_offset as u32).to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Helper to create a 3-entry archive, write its initial journal, and return `(zip_path, out_dir, jpath, info, data)`.
fn setup_three_entry_case(label: &str) -> (PathBuf, PathBuf, PathBuf, ArchiveInfo, [Vec<u8>; 3], TestDir) {
    let dir = TestDir::new(label);
    let zip_path = dir.path().join("sample.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let data = [
        b"alpha entry payload (deflated) ".repeat(12),
        b"beta entry payload (stored)".to_vec(),
        b"gamma entry payload (deflated) ".repeat(10),
    ];

    let zip_bytes = build_zip(&[
        SpecEntry::deflate("a.txt", &data[0]),
        SpecEntry::stored("b.txt", &data[1]),
        SpecEntry::deflate("c.txt", &data[2]),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut f = File::open(&zip_path).unwrap();
    let info = reader::read_archive_info(&mut f).unwrap();
    drop(f);

    let canonical_zip = fs::canonicalize(&zip_path).unwrap();
    let canonical_out = fs::canonicalize(&out_dir).unwrap();
    let writer = JournalWriter::create(&canonical_zip, &canonical_out, &info).unwrap();
    let jpath = writer.path().to_path_buf();
    drop(writer);

    (zip_path, out_dir, jpath, info, data, dir)
}

fn assert_all_match(out_dir: &Path, data: &[Vec<u8>; 3]) {
    let names = ["a.txt", "b.txt", "c.txt"];
    for (name, expected) in names.iter().zip(data.iter()) {
        let actual = fs::read(out_dir.join(name)).expect("read extracted file");
        assert_eq!(&actual, expected, "content mismatch for {name}");
        assert_eq!(crc32(&actual), crc32(expected), "CRC mismatch for {name}");
    }
}

#[test]
fn resume_incomplete_journal_with_untouched_zip_says_safe_to_restart() {
    let dir = TestDir::new("incomplete_safe");
    let zip_path = dir.path().join("sample.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let zip_bytes = build_zip(&[
        SpecEntry::stored("a.txt", b"hello"),
        SpecEntry::stored("b.txt", b"world"),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // Write only the header line (missing both Entry lines).
    let jpath = journal::journal_path_for(&zip_path);
    let header = JournalRecord::Header {
        version: 1,
        zip_path: fs::canonicalize(&zip_path).unwrap().to_string_lossy().into_owned(),
        output_dir: fs::canonicalize(&out_dir).unwrap().to_string_lossy().into_owned(),
        original_file_len: zip_bytes.len() as u64,
        is_zip64: false,
        central_dir_offset: 0,
        central_dir_size: 0,
        entry_count: 2,
    };
    fs::write(&jpath, format!("{}\n", serde_json::to_string(&header).unwrap())).unwrap();

    let err = resume_zip(&jpath).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExtractorError::JournalIncompleteSafeToRestart { .. }),
        "got {err:?}"
    );
    assert!(msg.contains("safe to start over"), "got: {msg}");
}

#[test]
fn resume_cleans_only_zipeater_temp_files() {
    let (zip_path, out_dir, jpath, _info, data, _dir) = setup_three_entry_case("tmp_cleanup");

    let ours = out_dir.join(".zip_extract_98765_4.tmp");
    let theirs = out_dir.join("user_keep.tmp");
    fs::write(&ours, b"partial").unwrap();
    fs::write(&theirs, b"do not delete").unwrap();

    let summary = resume_zip(&jpath).expect("resume should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert!(!ours.exists(), "ZipEater temp file should be deleted");
    assert_eq!(fs::read(&theirs).unwrap(), b"do not delete");
    assert_all_match(&out_dir, &data);
}

#[test]
fn resume_crash_after_finalize_before_logging_extracted_accepts_matching_file() {
    let (zip_path, out_dir, jpath, _info, data, _dir) = setup_three_entry_case("post_finalize");

    // Simulate crash right after c.txt was finalized on disk, before `extracted` was logged.
    fs::write(out_dir.join("c.txt"), &data[2]).unwrap();

    let summary = resume_zip(&jpath).expect("resume should accept valid c.txt");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert_all_match(&out_dir, &data);
}

#[test]
fn resume_crash_after_finalize_refuses_mismatched_existing_file() {
    let (_zip_path, out_dir, jpath, _info, _data, _dir) = setup_three_entry_case("bad_existing");

    // Wrong bytes already sitting at c.txt — must NEVER overwrite!
    fs::write(out_dir.join("c.txt"), b"WRONG CONTENT").unwrap();

    let err = resume_zip(&jpath).unwrap_err();
    assert!(matches!(err, ExtractorError::ResumeMismatch(_)), "got {err:?}");
    assert_eq!(fs::read(out_dir.join("c.txt")).unwrap(), b"WRONG CONTENT");
}

#[test]
fn resume_crash_after_logging_extracted_before_truncate() {
    let (zip_path, out_dir, jpath, info, data, _dir) = setup_three_entry_case("post_extracted");

    // c.txt extracted and logged, ZIP NOT truncated yet.
    fs::write(out_dir.join("c.txt"), &data[2]).unwrap();
    let parsed = journal::read_journal_with_offset(&jpath).unwrap();
    let mut jw = JournalWriter::open_for_append(&jpath, parsed.valid_prefix_len).unwrap();
    jw.record_extracted(2, info.entries[2].header_offset, data[2].len() as u64)
        .unwrap();
    drop(jw);

    let preview = inspect_resume(&jpath).unwrap();
    assert_eq!(preview.remaining_entries, 3);
    assert_eq!(preview.total_entries, 3);

    let summary = resume_zip(&jpath).expect("resume should truncate c and finish b & a");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert_all_match(&out_dir, &data);
}

#[test]
fn resume_crash_after_truncate_before_logging_truncated() {
    let (zip_path, out_dir, jpath, info, data, _dir) = setup_three_entry_case("post_truncate");

    // c.txt extracted, logged, AND ZIP truncated to c.header_offset, but `truncated` NOT logged.
    fs::write(out_dir.join("c.txt"), &data[2]).unwrap();
    let parsed = journal::read_journal_with_offset(&jpath).unwrap();
    let mut jw = JournalWriter::open_for_append(&jpath, parsed.valid_prefix_len).unwrap();
    jw.record_extracted(2, info.entries[2].header_offset, data[2].len() as u64)
        .unwrap();
    drop(jw);
    let zf = OpenOptions::new().write(true).open(&zip_path).unwrap();
    zf.set_len(info.entries[2].header_offset).unwrap();
    drop(zf);

    let summary = resume_zip(&jpath).expect("resume should log missing truncated and finish");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert_all_match(&out_dir, &data);
}

#[test]
fn resume_cuts_off_half_written_last_journal_line_before_appending() {
    let (zip_path, out_dir, jpath, info, data, _dir) = setup_three_entry_case("half_line");

    // Complete entry 2 properly, then append a half-written line.
    fs::write(out_dir.join("c.txt"), &data[2]).unwrap();
    let parsed = journal::read_journal_with_offset(&jpath).unwrap();
    let mut jw = JournalWriter::open_for_append(&jpath, parsed.valid_prefix_len).unwrap();
    jw.record_extracted(2, info.entries[2].header_offset, data[2].len() as u64)
        .unwrap();
    jw.record_truncated(2, info.entries[2].header_offset).unwrap();
    drop(jw);
    let zf = OpenOptions::new().write(true).open(&zip_path).unwrap();
    zf.set_len(info.entries[2].header_offset).unwrap();
    drop(zf);

    let mut jf = OpenOptions::new().append(true).open(&jpath).unwrap();
    jf.write_all(br#"{"type":"extracted","index":1,"hea"#).unwrap();
    jf.flush().unwrap();
    drop(jf);

    let summary = resume_zip(&jpath).expect("resume should cut half line and finish");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_all_match(&out_dir, &data);

    // Confirm the journal itself is now 100% clean (no trailing partial line!).
    let after = journal::read_journal_with_offset(&jpath).unwrap();
    assert!(!after.had_trailing_partial);
}

#[test]
fn resume_after_crash_during_a_resume() {
    let (zip_path, out_dir, jpath, info, data, _dir) = setup_three_entry_case("double_crash");

    // Crash #1 (during initial --shrink): c.txt completed; b.txt extracted+logged, NOT truncated.
    fs::write(out_dir.join("c.txt"), &data[2]).unwrap();
    fs::write(out_dir.join("b.txt"), &data[1]).unwrap();
    let parsed = journal::read_journal_with_offset(&jpath).unwrap();
    let mut jw = JournalWriter::open_for_append(&jpath, parsed.valid_prefix_len).unwrap();
    jw.record_extracted(2, info.entries[2].header_offset, data[2].len() as u64)
        .unwrap();
    jw.record_truncated(2, info.entries[2].header_offset).unwrap();
    jw.record_extracted(1, info.entries[1].header_offset, data[1].len() as u64)
        .unwrap();
    drop(jw);
    let zf = OpenOptions::new().write(true).open(&zip_path).unwrap();
    zf.set_len(info.entries[2].header_offset).unwrap();
    drop(zf);

    // Crash #2 (during first --resume): b.txt truncated, half-written `truncated` line appended!
    let zf = OpenOptions::new().write(true).open(&zip_path).unwrap();
    zf.set_len(info.entries[1].header_offset).unwrap();
    drop(zf);
    let mut jf = OpenOptions::new().append(true).open(&jpath).unwrap();
    jf.write_all(br#"{"type":"truncated","index":1,"new"#).unwrap();
    jf.flush().unwrap();
    drop(jf);

    // Second --resume must cut the half-written line, verify b.txt, log truncated(1),
    // extract a.txt, truncate to 0, and leave a completely valid journal!
    let preview = inspect_resume(&jpath).unwrap();
    assert_eq!(preview.remaining_entries, 2);

    let summary = resume_zip(&jpath).expect("second resume should finish cleanly");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert_all_match(&out_dir, &data);

    let after = journal::read_journal_with_offset(&jpath).unwrap();
    assert!(!after.had_trailing_partial);
}

#[test]
fn resume_refuses_non_gapless_progress_records() {
    let (_zip_path, _out_dir, jpath, info, data, _dir) = setup_three_entry_case("gap_prefix");

    // Log entry 1 BEFORE entry 2 — violates gapless descending prefix!
    let parsed = journal::read_journal_with_offset(&jpath).unwrap();
    let mut jw = JournalWriter::open_for_append(&jpath, parsed.valid_prefix_len).unwrap();
    jw.record_extracted(1, info.entries[1].header_offset, data[1].len() as u64)
        .unwrap();
    drop(jw);

    let err = resume_zip(&jpath).unwrap_err();
    assert!(matches!(err, ExtractorError::ResumeMismatch(_)), "got {err:?}");
}

#[test]
fn resume_refuses_mismatched_zip_length_or_tampered_local_header() {
    let (zip_path, _out_dir, jpath, _info, _data, _dir) = setup_three_entry_case("bad_zip");

    // Corrupt first byte of entry 0's Local File Header signature while keeping length identical.
    let mut bytes = fs::read(&zip_path).unwrap();
    bytes[0] ^= 0xFF;
    fs::write(&zip_path, &bytes).unwrap();

    let err = resume_zip(&jpath).unwrap_err();
    assert!(matches!(err, ExtractorError::ResumeMismatch(_)), "got {err:?}");

    // Also test wrong ZIP length.
    bytes.push(0);
    fs::write(&zip_path, &bytes).unwrap();
    let err2 = resume_zip(&jpath).unwrap_err();
    assert!(matches!(err2, ExtractorError::ResumeMismatch(_)), "got {err2:?}");
}

#[test]
fn resume_redoes_space_check_for_remaining_entries() {
    let (_zip_path, _out_dir, jpath, _info, _data, _dir) = setup_three_entry_case("space_check");

    let err = resume_zip_with_free_space_override(&jpath, Some((true, 100, 4096, 100, 4096)))
        .unwrap_err();
    assert!(
        matches!(err, ExtractorError::InsufficientSpace { .. }),
        "got {err:?}"
    );
}
