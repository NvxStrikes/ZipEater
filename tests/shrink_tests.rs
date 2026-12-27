use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use zipeater::crc::crc32;
use zipeater::error::ExtractorError;
use zipeater::journal::{self, JournalRecord};
use zipeater::shrink::{shrink_zip, shrink_zip_with_free_space_override};

static SHRINK_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let id = SHRINK_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "zipeater_shrink_test_{label}_{}_{id}",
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
    crc_override: Option<u32>,
}

impl SpecEntry {
    fn stored(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 0,
            crc_override: None,
        }
    }

    fn deflate(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 8,
            crc_override: None,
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
        let crc = spec.crc_override.unwrap_or_else(|| crc32(&spec.data));
        let name_bytes = spec.name.as_bytes();

        // Local File Header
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

        // Central Directory File Header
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

    // EOCD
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

#[test]
fn shrink_extracts_all_truncates_zip_and_records_journal() {
    let dir = TestDir::new("basic");
    let zip_path = dir.path().join("archive.zip");
    let out_dir = dir.path().join("out");

    let zip_bytes = build_zip(&[
        SpecEntry::stored("first.txt", b"first file contents"),
        SpecEntry::deflate("sub/second.txt", &b"second file repeated ".repeat(20)),
        SpecEntry::stored("third.txt", b"third file"),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let summary = shrink_zip(&zip_path, &out_dir).expect("shrink should succeed");
    assert_eq!(summary.files_extracted, 3);
    assert_eq!(summary.original_zip_bytes, zip_bytes.len() as u64);
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);

    assert_eq!(fs::read(out_dir.join("first.txt")).unwrap(), b"first file contents");
    assert_eq!(
        fs::read(out_dir.join("sub").join("second.txt")).unwrap(),
        b"second file repeated ".repeat(20)
    );
    assert_eq!(fs::read(out_dir.join("third.txt")).unwrap(), b"third file");

    let records = journal::read_journal(&summary.journal_path).expect("read journal");
    let canonical_out = fs::canonicalize(&out_dir).unwrap().to_string_lossy().into_owned();
    match &records[0] {
        JournalRecord::Header { output_dir, .. } => {
            assert_eq!(output_dir, &canonical_out);
        }
        other => panic!("expected Header as first journal record, got {other:?}"),
    }
    let entries = records
        .iter()
        .filter(|r| matches!(r, JournalRecord::Entry(_)))
        .count();
    let extracted = records
        .iter()
        .filter(|r| matches!(r, JournalRecord::Extracted { .. }))
        .count();
    let truncated = records
        .iter()
        .filter(|r| matches!(r, JournalRecord::Truncated { .. }))
        .count();
    assert_eq!(entries, 3);
    assert_eq!(extracted, 3);
    assert_eq!(truncated, 3);
}

#[test]
fn shrink_refuses_existing_journal_without_touching_zip() {
    let dir = TestDir::new("existing_journal");
    let zip_path = dir.path().join("archive.zip");
    let out_dir = dir.path().join("out");
    let jpath = journal::journal_path_for(&zip_path);

    let zip_bytes = build_zip(&[SpecEntry::stored("a.txt", b"hello")]);
    fs::write(&zip_path, &zip_bytes).unwrap();
    fs::write(&jpath, b"old journal").unwrap();

    let err = shrink_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::InvalidJournal(_)), "got {err:?}");
    assert_eq!(fs::read(&jpath).unwrap(), b"old journal");
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
    assert!(!out_dir.join("a.txt").exists());
}

#[test]
fn shrink_checks_unfinished_journal_before_parsing_zip_and_shows_resume_command() {
    let dir = TestDir::new("unfinished_journal");
    let zip_path = dir.path().join("partial.zip");
    let out_dir = dir.path().join("out");
    let jpath = journal::journal_path_for(&zip_path);

    // Deliberately write a ZIP with NO Central Directory (as after a crash).
    fs::write(&zip_path, b"no central dir here").unwrap();
    let header = JournalRecord::Header {
        version: 1,
        zip_path: zip_path.to_string_lossy().into_owned(),
        output_dir: out_dir.to_string_lossy().into_owned(),
        original_file_len: 100,
        is_zip64: false,
        central_dir_offset: 60,
        central_dir_size: 20,
        entry_count: 3,
    };
    let trunc = JournalRecord::Truncated {
        index: 2,
        new_zip_len: 50,
    };
    fs::write(
        &jpath,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&header).unwrap(),
            serde_json::to_string(&trunc).unwrap()
        ),
    )
    .unwrap();

    let err = shrink_zip(&zip_path, &out_dir).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("UNFINISHED"), "got: {msg}");
    assert!(
        msg.contains(&format!("zipeater --resume \"{}\"", jpath.display())),
        "expected exact --resume command in: {msg}"
    );
}

#[test]
fn shrink_checks_finished_journal_before_parsing_zip_and_reports_finished() {
    let dir = TestDir::new("finished_journal");
    let zip_path = dir.path().join("done.zip");
    let out_dir = dir.path().join("out");
    let jpath = journal::journal_path_for(&zip_path);

    // Finished ZIP is 0 bytes (no Central Directory).
    fs::write(&zip_path, b"").unwrap();
    let header = JournalRecord::Header {
        version: 1,
        zip_path: zip_path.to_string_lossy().into_owned(),
        output_dir: out_dir.to_string_lossy().into_owned(),
        original_file_len: 100,
        is_zip64: false,
        central_dir_offset: 60,
        central_dir_size: 20,
        entry_count: 1,
    };
    let trunc = JournalRecord::Truncated {
        index: 0,
        new_zip_len: 0,
    };
    fs::write(
        &jpath,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&header).unwrap(),
            serde_json::to_string(&trunc).unwrap()
        ),
    )
    .unwrap();

    let err = shrink_zip(&zip_path, &out_dir).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ALREADY FINISHED"), "got: {msg}");
}

#[cfg(windows)]
#[test]
fn shrink_refuses_zip_held_open_by_another_handle() {
    let dir = TestDir::new("exclusive_lock");
    let zip_path = dir.path().join("locked.zip");
    let out_dir = dir.path().join("out");

    let zip_bytes = build_zip(&[SpecEntry::stored("a.txt", b"hello")]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // Hold another handle open so share_mode(0) must fail.
    let _holder = File::open(&zip_path).unwrap();

    let err = shrink_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::Io(_)));
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
    assert!(!journal::journal_path_for(&zip_path).exists());
}

#[test]
fn shrink_stops_midway_and_leaves_remaining_entries_recoverable_from_journal() {
    let dir = TestDir::new("midway_fail");
    let zip_path = dir.path().join("partial.zip");
    let out_dir = dir.path().join("out");

    let data_a = b"entry A must stay recoverable!".to_vec();
    let data_b = b"entry B has bad CRC".to_vec();
    let data_c = b"entry C extracts first and is truncated".to_vec();

    let mut bad_b = SpecEntry::stored("b.txt", &data_b);
    bad_b.crc_override = Some(0xDEAD_BEEF);

    let zip_bytes = build_zip(&[
        SpecEntry::deflate("a.txt", &data_a),
        bad_b,
        SpecEntry::stored("c.txt", &data_c),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let err = shrink_zip(&zip_path, &out_dir).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("PARTIAL"), "expected PARTIAL warning in: {msg}");
    assert!(
        msg.contains("DO NOT delete the journal"),
        "expected keep-journal warning in: {msg}"
    );
    let jpath = journal::journal_path_for(&zip_path);
    let canonical_jpath = fs::canonicalize(&jpath).unwrap();
    assert!(
        msg.contains(&canonical_jpath.display().to_string()),
        "expected journal path in warning: {msg}"
    );
    match &err {
        ExtractorError::ShrinkPartialFailure {
            journal_path,
            cause,
            ..
        } => {
            assert_eq!(journal_path, &canonical_jpath);
            assert!(matches!(**cause, ExtractorError::CrcMismatch { .. }));
        }
        other => panic!("expected ShrinkPartialFailure, got {other:?}"),
    }

    // C (highest offset) was extracted and verified before B failed.
    assert_eq!(fs::read(out_dir.join("c.txt")).unwrap(), data_c);
    // B failed CRC and must NOT exist; A was never processed yet.
    assert!(!out_dir.join("b.txt").exists());
    assert!(!out_dir.join("a.txt").exists());

    // Read the journal and confirm ZIP was truncated to C's header_offset (NOT B's!).
    let records = journal::read_journal(&jpath).expect("read journal after failure");

    let mut entry_a = None;
    let mut entry_c = None;
    let mut truncated_len = None;
    for rec in &records {
        match rec {
            JournalRecord::Entry(e) if e.name == "a.txt" => entry_a = Some(e.clone()),
            JournalRecord::Entry(e) if e.name == "c.txt" => entry_c = Some(e.clone()),
            JournalRecord::Truncated { index: 2, new_zip_len } => {
                truncated_len = Some(*new_zip_len);
            }
            JournalRecord::Truncated { index: 0 | 1, .. } => {
                panic!("entries 0 and 1 must NOT have been truncated!");
            }
            _ => {}
        }
    }

    let entry_a = entry_a.expect("entry a in journal");
    let entry_c = entry_c.expect("entry c in journal");
    let zip_len_now = fs::metadata(&zip_path).unwrap().len();
    assert_eq!(truncated_len, Some(entry_c.header_offset));
    assert_eq!(zip_len_now, entry_c.header_offset);

    // Prove entry A is still 100% recoverable from the shrunk ZIP + journal metadata.
    let mut zip_file = File::open(&zip_path).unwrap();
    zip_file.seek(SeekFrom::Start(entry_a.data_offset)).unwrap();
    let mut compressed = vec![0u8; entry_a.compressed_size as usize];
    zip_file.read_exact(&mut compressed).unwrap();
    let mut dec = DeflateDecoder::new(&compressed[..]);
    let mut recovered_a = Vec::new();
    dec.read_to_end(&mut recovered_a).unwrap();
    assert_eq!(recovered_a, data_a);
    assert_eq!(crc32(&recovered_a), entry_a.crc32);
}

#[test]
fn shrink_rejects_highly_compressible_files_when_simulated_run_exceeds_space() {
    let dir = TestDir::new("compressible_space");
    let zip_path = dir.path().join("bombshell.zip");
    let out_dir = dir.path().join("out");

    // 3 files, each 200 KB of zeros (compresses to ~250 bytes each).
    // A naive "largest single file" check would only ask for ~200 KB,
    // so offering 400 KB free space would have passed.
    // Our full-run simulation sees ~600 KB peak + journal + margin and refuses!
    let big_zeros = vec![0u8; 200_000];
    let zip_bytes = build_zip(&[
        SpecEntry::deflate("z1.bin", &big_zeros),
        SpecEntry::deflate("z2.bin", &big_zeros),
        SpecEntry::deflate("z3.bin", &big_zeros),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // (same_volume=true, out_avail=400_000, out_cluster=4096, jrn_avail=400_000, jrn_cluster=4096)
    let err = shrink_zip_with_free_space_override(
        &zip_path,
        &out_dir,
        Some((true, 400_000, 4096, 400_000, 4096)),
    )
    .unwrap_err();

    assert!(
        matches!(err, ExtractorError::InsufficientSpace { .. }),
        "expected InsufficientSpace, got {err:?}"
    );
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
    assert!(!journal::journal_path_for(&zip_path).exists());
}

#[test]
fn shrink_handles_emoji_and_urdu_filenames() {
    let dir = TestDir::new("unicode_names");
    let zip_path = dir.path().join("unicode.zip");
    let out_dir = dir.path().join("out");

    let emoji_name = "🎉_party.txt";
    let urdu_name = "سلام/اردو_فائل.txt";
    let emoji_data = "celebrate! 🥳".as_bytes();
    let urdu_data = "السلام علیکم".as_bytes();

    let zip_bytes = build_zip(&[
        SpecEntry::stored(emoji_name, emoji_data),
        SpecEntry::deflate(urdu_name, urdu_data),
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let summary = shrink_zip(&zip_path, &out_dir).expect("shrink unicode zip");
    assert_eq!(summary.files_extracted, 2);
    assert_eq!(summary.final_zip_bytes, 0);

    assert_eq!(fs::read(out_dir.join("🎉_party.txt")).unwrap(), emoji_data);
    assert_eq!(
        fs::read(out_dir.join("سلام").join("اردو_فائل.txt")).unwrap(),
        urdu_data
    );

    let records = journal::read_journal(&summary.journal_path).expect("read unicode journal");
    let names: Vec<String> = records
        .into_iter()
        .filter_map(|r| match r {
            JournalRecord::Entry(e) => Some(e.name),
            _ => None,
        })
        .collect();
    assert!(names.contains(&emoji_name.to_string()));
    assert!(names.contains(&urdu_name.to_string()));
}
